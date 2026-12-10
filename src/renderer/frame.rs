//! Per-frame draw-pass orchestration and the optional QA self-capture path.
//!
//! The draw pass order is load-bearing and preserved verbatim from the
//! historical monolithic renderer:
//!
//! 1. lower-scene texture clear pass (transparent)
//! 2. Liquid Glass base pass (page frame + scrolling tile halos, backdrop)
//! 3. tile fill pass (opaque app fills; folder fallback fills are discarded)
//! 4. nested grid Liquid Glass pass (closed folder containers)
//! 5. grid icon + text pass (content above nested glass)
//! 6. edit-badge glass + foreground marks (above grid, below dragged icon)
//! 7. isolated dragged-folder Liquid Glass pass
//! 8. drag overlay pass (dragged tile + icon on top)
//! 9. Liquid Glass control pass (capsule + gear merge)
//! 10. control overlay pass (control ink, gear ink, control text)
//! 11. optional lower-scene Dual-Kawase blur + rounded focus composite
//! 12. focus tint backdrop
//! 13. settings completed-scene checkpoint + per-surface Liquid Glass pass
//! 14. Liquid Glass folder panel pass (modal)
//! 15. modal/settings content pass
//! 16. Liquid Glass context-menu pass (isolated SDF field above modal)
//! 17. context-menu content pass (tiles, ink, text)
//!
//! The per-frame uniform updates are tiny (viewport + scroll + time + drag);
//! no static scene is rebuilt here.

use wgpu::{Color, TextureViewDescriptor};

use crate::renderer::tiles::TileInstance;

use super::controls::ControlUniforms;
use super::focus_blur::FocusBlurParams;
use super::tiles::Uniforms;
use super::{CompletedSceneLane, DrawArgs, Renderer};

enum RenderFrame {
    Surface(wgpu::SurfaceTexture),
    Offscreen(wgpu::Texture),
}

impl RenderFrame {
    fn texture(&self) -> &wgpu::Texture {
        match self {
            Self::Surface(frame) => &frame.texture,
            Self::Offscreen(texture) => texture,
        }
    }

    fn present(self) {
        if let Self::Surface(frame) = self {
            frame.present();
        }
    }
}

impl Renderer {
    /// Render one frame.
    pub fn render(&mut self, args: &DrawArgs) {
        let clip = self.frame_clip;
        self.liquid_glass.set_presentation(
            args.presentation,
            [clip.0, clip.1, clip.2, clip.3],
            args.presentation_motion[0],
        );
        // Update uniforms (tiny, every frame).
        self.queue.write_buffer(
            &self.uniform_buffer,
            0,
            bytemuck::bytes_of(&Uniforms {
                viewport: [args.viewport.0 as f32, args.viewport.1 as f32],
                scroll_x: args.scroll_x,
                time: args.time,
                frame_center: [clip.0, clip.1],
                frame_half_size: [clip.2, clip.3],
                frame_radius: clip.4,
                drag_active: args.drag_active,
                drag_pos: [args.drag_pos.0, args.drag_pos.1],
                presentation: args.presentation,
                presentation_motion: args.presentation_motion,
            }),
        );

        let frame = if let Some(surface) = &self.surface {
            match surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(frame)
                | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => RenderFrame::Surface(frame),
                wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                    eprintln!("surface outdated/lost; skipping frame");
                    return;
                }
                wgpu::CurrentSurfaceTexture::Timeout => return,
                wgpu::CurrentSurfaceTexture::Occluded => return,
                wgpu::CurrentSurfaceTexture::Validation => {
                    eprintln!("surface validation error; skipping frame");
                    return;
                }
            }
        } else if let Some(texture) = &self.qa_offscreen {
            RenderFrame::Offscreen(texture.clone())
        } else {
            eprintln!("renderer has neither a surface nor an offscreen target");
            return;
        };
        self.frame_metrics.mark(1);
        let surface_view = frame
            .texture()
            .create_view(&TextureViewDescriptor::default());
        // Keep every in-app layer in linear-premultiplied sample space. Only
        // the final unblended pass converts to the OS stored-channel contract.
        let view = self.presentation.view();
        let focus_blur_params = self
            .prepared_model
            .ink
            .iter()
            .find(|batch| batch.lane == crate::ui_model::render_model::InkLane::Backdrop)
            .and_then(|batch| batch.views.iter().find(|view| view.scene_blur > 0.001))
            .map(|focus| FocusBlurParams {
                viewport: args.viewport,
                center: [focus.center.x, focus.center.y],
                half_size: [focus.stroke, focus.extent],
                radius: focus.corner_radius,
                strength: focus.scene_blur,
            })
            .unwrap_or(FocusBlurParams {
                viewport: args.viewport,
                center: [clip.0, clip.1],
                half_size: [clip.2, clip.3],
                radius: clip.4,
                strength: 0.0,
            });
        let scene_view = self.focus_blur.scene_view();
        let settings_scene_key =
            self.scene_content_key(args, &focus_blur_params, CompletedSceneLane::Settings);
        let menu_scene_key =
            self.scene_content_key(args, &focus_blur_params, CompletedSceneLane::ContextMenu);

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame encoder"),
            });

        let profile_scope = self.gpu_profiler.begin("lower_scene_clear", &mut encoder);
        {
            let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("lower scene clear pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: scene_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(Color {
                            r: 0.0,
                            g: 0.0,
                            b: 0.0,
                            a: 0.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            drop(pass);
        }
        self.gpu_profiler.end(&mut encoder, profile_scope);

        let profile_scope = self.gpu_profiler.begin("base_liquid_glass", &mut encoder);
        self.liquid_glass.render(
            &self.device,
            &self.queue,
            &mut self.gpu_profiler,
            &mut encoder,
            scene_view,
            args.scroll_x,
            args.defer_backdrop_capture,
        );
        self.gpu_profiler.end(&mut encoder, profile_scope);

        let instance_count = self.instance_buffer.len();
        let icon_instance_count = self.icon_instance_buffer.len();
        let top_level_drag_active = self.top_level_dragged_tile_instance && instance_count > 0;
        let normal_tile_count = if top_level_drag_active {
            instance_count - 1
        } else {
            instance_count
        };
        let dragged_icon_count = self.dragged_icon_instance_count.min(icon_instance_count);
        let drag_icon_active = dragged_icon_count > 0;
        let normal_icon_count = icon_instance_count - dragged_icon_count;
        let normal_text_count = self
            .text_instance_buffer
            .len()
            .saturating_sub(self.dragged_text_instance_count);

        let profile_scope = self.gpu_profiler.begin("grid_tile_fill", &mut encoder);
        if normal_tile_count > 0 {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("tile fill pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: scene_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });

            // Normal color tiles. The dragged tile, if any, is withheld and
            // drawn again after badges so its lifted visual unit stays above
            // every non-dragged edit badge.
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.uniform_bind_group, &[]);
            pass.set_vertex_buffer(0, self.instance_buffer.buffer().slice(..));
            // 6 verts per quad (two tris), instance_count quads.
            pass.draw(0..6, 0..normal_tile_count);
        }
        self.gpu_profiler.end(&mut encoder, profile_scope);

        let profile_scope = self.gpu_profiler.begin("folder_grid_glass", &mut encoder);
        self.liquid_glass.render_grid_overlay(
            &self.device,
            &self.queue,
            &mut encoder,
            scene_view,
            args.scroll_x,
            args.time,
        );
        self.gpu_profiler.end(&mut encoder, profile_scope);

        let profile_scope = self.gpu_profiler.begin("grid_icons_text", &mut encoder);
        if normal_icon_count > 0 || normal_text_count > 0 {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("grid icon and text pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: scene_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });

            // Normal icons: drawn over the color tiles before labels. The
            // dragged icon, if any, is withheld until after text.
            if normal_icon_count > 0 {
                if let Some(buf) = self.icon_instance_buffer.as_ref() {
                    pass.set_pipeline(&self.icon_pipeline);
                    pass.set_bind_group(0, &self.icon_atlas_bind_group, &[]);
                    pass.set_vertex_buffer(0, buf.slice(..));
                    pass.draw(0..6, 0..normal_icon_count);
                }
            }

            // Text labels: same pass, third draw call. Uses the same
            // uniform (scroll/viewport) plus the atlas texture.
            if normal_text_count > 0 {
                if let Some(buf) = self.text_instance_buffer.as_ref() {
                    pass.set_pipeline(&self.text_pipeline);
                    pass.set_bind_group(0, &self.atlas_bind_group, &[]);
                    pass.set_vertex_buffer(0, buf.slice(..));
                    pass.draw(0..6, 0..normal_text_count);
                }
            }
        }
        self.gpu_profiler.end(&mut encoder, profile_scope);

        // Edit badges sit above the normal grid but below the lifted dragged
        // icon. The bottom control remains a later, screen-fixed overlay.
        self.queue.write_buffer(
            &self.control_uniform_buffer,
            0,
            bytemuck::bytes_of(&ControlUniforms {
                viewport_scroll: [
                    args.viewport.0 as f32,
                    args.viewport.1 as f32,
                    args.scroll_x,
                    args.time,
                ],
                frame_center_radius: [clip.0, clip.1, clip.4, args.drag_active],
                frame_half_size: [clip.2, clip.3, args.drag_pos.0, args.drag_pos.1],
                presentation: args.presentation,
                presentation_motion: args.presentation_motion,
            }),
        );
        let profile_scope = self.gpu_profiler.begin("edit_badge_glass", &mut encoder);
        self.liquid_glass.render_badges(
            &self.queue,
            &mut encoder,
            scene_view,
            args.scroll_x,
            args.time,
        );
        self.gpu_profiler.end(&mut encoder, profile_scope);
        let profile_scope = self.gpu_profiler.begin("edit_badge_ink", &mut encoder);
        if self.badge_instance_buffer.len() > 0 {
            if let Some(buf) = self.badge_instance_buffer.as_ref() {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("edit badge foreground pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: scene_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&self.control_pipeline);
                pass.set_bind_group(0, &self.control_bind_group, &[]);
                pass.set_vertex_buffer(0, buf.slice(..));
                pass.draw(0..6, 0..self.badge_instance_buffer.len());
            }
        }
        self.gpu_profiler.end(&mut encoder, profile_scope);

        let profile_scope = self
            .gpu_profiler
            .begin("drag_folder_liquid_glass", &mut encoder);
        self.liquid_glass
            .render_drag_overlay(&self.queue, &mut encoder, scene_view, args.time);
        self.gpu_profiler.end(&mut encoder, profile_scope);

        let profile_scope = self
            .gpu_profiler
            .begin("top_level_drag_overlay", &mut encoder);
        if top_level_drag_active || drag_icon_active || self.dragged_text_instance_count > 0 {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("drag overlay pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: scene_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });

            if top_level_drag_active {
                let stride = std::mem::size_of::<TileInstance>() as wgpu::BufferAddress;
                let offset = stride * normal_tile_count as wgpu::BufferAddress;
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &self.uniform_bind_group, &[]);
                pass.set_vertex_buffer(0, self.instance_buffer.buffer().slice(offset..));
                pass.draw(0..6, 0..1);
            }
            if drag_icon_active {
                if let Some(buf) = self.icon_instance_buffer.as_ref() {
                    let stride = std::mem::size_of::<crate::renderer::icon_pipeline::IconInstance>()
                        as wgpu::BufferAddress;
                    let offset = stride * normal_icon_count as wgpu::BufferAddress;
                    pass.set_pipeline(&self.icon_pipeline);
                    pass.set_bind_group(0, &self.icon_atlas_bind_group, &[]);
                    pass.set_vertex_buffer(0, buf.slice(offset..));
                    pass.draw(0..6, 0..dragged_icon_count);
                }
            }
            if self.dragged_text_instance_count > 0 {
                if let Some(buf) = self.text_instance_buffer.as_ref() {
                    pass.set_pipeline(&self.text_pipeline);
                    pass.set_bind_group(0, &self.atlas_bind_group, &[]);
                    pass.set_vertex_buffer(0, buf.slice(..));
                    pass.draw(0..6, normal_text_count..self.text_instance_buffer.len());
                }
            }
        }
        self.gpu_profiler.end(&mut encoder, profile_scope);

        let profile_scope = self
            .gpu_profiler
            .begin("control_liquid_glass", &mut encoder);
        self.liquid_glass
            .render_control(&self.queue, &mut encoder, scene_view);
        self.gpu_profiler.end(&mut encoder, profile_scope);

        // The bottom capsule and gear replace their backdrop, unlike hover/
        // interaction glass. Capture the finished lower scene (including a
        // dragged icon) before drawing either; never sample their own glass/ink.
        if self.liquid_glass.has_bottom_bar_glass() {
            self.gpu_profiler.resolve(&mut encoder);
            let submission = self.queue.submit(std::iter::once(encoder.finish()));
            self.frame_metrics.wait_for_gpu(&self.device, submission, 4);
            self.liquid_glass.prepare_bottom_bar_scene_blur(
                &self.device,
                &self.queue,
                &mut self.gpu_profiler,
                self.focus_blur.scene_texture(),
            );
            // The completed-scene workspace is shared serially with settings/
            // menus. Their cached pixels no longer describe its contents.
            self.completed_scene_cache = None;
            encoder = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("bottom bar and control content encoder"),
                });
            let profile_scope = self.gpu_profiler.begin("bottom_bar_glass", &mut encoder);
            self.liquid_glass.render_bottom_bar(
                &self.queue,
                &mut encoder,
                scene_view,
                &self.gpu_profiler,
            );
            self.gpu_profiler.end(&mut encoder, profile_scope);
        }

        let profile_scope = self.gpu_profiler.begin("control_content", &mut encoder);
        if self.control_instance_buffer.len() > 0
            || self.gear_instance_buffer.len() > 0
            || self.control_text_instance_buffer.len() > 0
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("control overlay pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: scene_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if self.control_instance_buffer.len() > 0 {
                if let Some(buf) = self.control_instance_buffer.as_ref() {
                    pass.set_pipeline(&self.control_pipeline);
                    pass.set_bind_group(0, &self.control_bind_group, &[]);
                    pass.set_vertex_buffer(0, buf.slice(..));
                    pass.draw(0..6, 0..self.control_instance_buffer.len());
                }
            }
            // Corner gear ink shares the control ink pipeline.
            if self.gear_instance_buffer.len() > 0 {
                if let Some(buf) = self.gear_instance_buffer.as_ref() {
                    pass.set_pipeline(&self.control_pipeline);
                    pass.set_bind_group(0, &self.control_bind_group, &[]);
                    pass.set_vertex_buffer(0, buf.slice(..));
                    pass.draw(0..6, 0..self.gear_instance_buffer.len());
                }
            }
            if self.control_text_instance_buffer.len() > 0 {
                if let Some(buf) = self.control_text_instance_buffer.as_ref() {
                    pass.set_pipeline(&self.control_text_pipeline);
                    pass.set_bind_group(0, &self.control_text_bind_group, &[]);
                    pass.set_vertex_buffer(0, buf.slice(..));
                    pass.draw(0..6, 0..self.control_text_instance_buffer.len());
                }
            }
        }
        self.gpu_profiler.end(&mut encoder, profile_scope);

        // Finish the complete lower scene before any blur pass samples it.
        // The pyramid uses separate submissions because wgpu/D3D12 cannot
        // read and write successive levels inside one texture usage scope.
        self.gpu_profiler.resolve(&mut encoder);
        let submission = self.queue.submit(std::iter::once(encoder.finish()));
        self.frame_metrics.wait_for_gpu(&self.device, submission, 5);
        if focus_blur_params.strength > 0.001 {
            // The veil pyramid depends only on the lower-scene texture, not on
            // the animating veil strength; skip it while that content is
            // unchanged and keep compositing from the cached blur.
            let scene_texture_key = self.scene_texture_key(args);
            if self.focus_blur_cache != Some(scene_texture_key) {
                self.focus_blur
                    .blur(&self.device, &self.queue, &mut self.gpu_profiler);
                self.focus_blur_cache = Some(scene_texture_key);
            }
        }
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("modal and focus encoder"),
            });
        let profile_scope = self
            .gpu_profiler
            .begin("focus_blur_composite", &mut encoder);
        self.focus_blur
            .composite(&self.queue, &mut encoder, &view, focus_blur_params);
        self.gpu_profiler.end(&mut encoder, profile_scope);

        // Generic modal focus tint. The lower-scene blur has already replaced
        // sharp grid content inside the same rounded geometry.
        let profile_scope = self.gpu_profiler.begin("focus_veil_tint", &mut encoder);
        if self.backdrop_instance_buffer.len() > 0 {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("modal backdrop pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if let Some(buf) = self.backdrop_instance_buffer.as_ref() {
                pass.set_pipeline(&self.control_pipeline);
                pass.set_bind_group(0, &self.control_bind_group, &[]);
                pass.set_vertex_buffer(0, buf.slice(..));
                pass.draw(0..6, 0..self.backdrop_instance_buffer.len());
            }
        }
        self.gpu_profiler.end(&mut encoder, profile_scope);

        // Settings uses the same completed-scene contract as the context menu:
        // capture the pixels after the Glass Focus Veil and before the
        // settings surface, flatten them over the desktop capture, and blur
        // that result in a dedicated full-resolution output.
        if self.liquid_glass.has_settings_panel_glass()
            && self.completed_scene_cache
                != Some((settings_scene_key, CompletedSceneLane::Settings))
        {
            self.gpu_profiler.resolve(&mut encoder);
            self.queue.submit(std::iter::once(encoder.finish()));
            self.liquid_glass.prepare_settings_panel_scene_blur(
                &self.device,
                &self.queue,
                &mut self.gpu_profiler,
                &self.presentation.texture,
            );
            self.completed_scene_cache = Some((settings_scene_key, CompletedSceneLane::Settings));
            encoder = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("settings panel encoder"),
                });
        }

        // Generic dynamic modal Liquid Glass surface.
        let profile_scope = self.gpu_profiler.begin("modal_liquid_glass", &mut encoder);
        self.liquid_glass
            .render_settings_panel(&self.queue, &mut encoder, &view);
        self.gpu_profiler.end(&mut encoder, profile_scope);

        // Settings ink (including the switch track) is placed below the
        // interactive thumb lens. The lens then samples the already-rendered
        // track, matching the single cooperative glass construction used by
        // the iOS reference instead of painting the track over the lens.
        let profile_scope = self
            .gpu_profiler
            .begin("settings_underlay_content", &mut encoder);
        if self.settings_instance_buffer.len() > 0 {
            if let Some(buf) = self.settings_instance_buffer.as_ref() {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("settings underlay content pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&self.control_pipeline);
                pass.set_bind_group(0, &self.control_bind_group, &[]);
                pass.set_vertex_buffer(0, buf.slice(..));
                pass.draw(0..6, 0..self.settings_instance_buffer.len());
            }
        }
        self.gpu_profiler.end(&mut encoder, profile_scope);

        // Settings toggle lenses are deliberately composited after the panel
        // surface and its underlay content. Capture that completed scene now
        // so each thumb can refract the actual green/white track below it.
        if self.liquid_glass.has_settings_control_glass() {
            self.liquid_glass
                .prepare_settings_control_scene(&mut encoder, &self.presentation.texture);
        }

        let profile_scope = self
            .gpu_profiler
            .begin("settings_control_glass", &mut encoder);
        self.liquid_glass
            .render_settings_controls(&self.queue, &mut encoder, &view);
        self.gpu_profiler.end(&mut encoder, profile_scope);

        // Generic fixed modal content, plus settings-specific content, on top
        // of the modal glass.
        let profile_scope = self.gpu_profiler.begin("modal_content", &mut encoder);
        if self.modal_tile_instance_buffer.len() > 0
            || self.modal_icon_instance_buffer.len() > 0
            || self.modal_instance_buffer.len() > 0
            || self.modal_text_instance_buffer.len() > 0
            || self.settings_instance_buffer.len() > 0
            || self.settings_text_instance_buffer.len() > 0
        {
            let modal_tile_count = self.modal_tile_instance_buffer.len();
            let normal_modal_tile_count =
                modal_tile_count.saturating_sub(u32::from(self.modal_dragged_tile_instance));
            let modal_icon_count = self.modal_icon_instance_buffer.len();
            let normal_modal_icon_count =
                modal_icon_count.saturating_sub(u32::from(self.modal_dragged_icon_instance));
            let normal_modal_text_count = self
                .modal_text_instance_buffer
                .len()
                .saturating_sub(self.modal_dragged_text_instance_count);
            let full_scissor = (0, 0, self.config.width.max(1), self.config.height.max(1));
            let content_scissor = self
                .modal_clip_rect
                .map(|rect| {
                    let x = rect.x.floor().max(0.0) as u32;
                    let y = rect.y.floor().max(0.0) as u32;
                    let max_x = rect.max_x().ceil().clamp(0.0, self.config.width as f32) as u32;
                    let max_y = rect.max_y().ceil().clamp(0.0, self.config.height as f32) as u32;
                    (
                        x.min(self.config.width.saturating_sub(1)),
                        y.min(self.config.height.saturating_sub(1)),
                        max_x.saturating_sub(x).max(1),
                        max_y.saturating_sub(y).max(1),
                    )
                })
                .unwrap_or(full_scissor);
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("modal content pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_scissor_rect(
                    content_scissor.0,
                    content_scissor.1,
                    content_scissor.2,
                    content_scissor.3,
                );
                if normal_modal_tile_count > 0 {
                    pass.set_pipeline(&self.pipeline);
                    pass.set_bind_group(0, &self.uniform_bind_group, &[]);
                    pass.set_vertex_buffer(0, self.modal_tile_instance_buffer.buffer().slice(..));
                    pass.draw(0..6, 0..normal_modal_tile_count);
                }
                if normal_modal_icon_count > 0 {
                    if let Some(buf) = self.modal_icon_instance_buffer.as_ref() {
                        pass.set_pipeline(&self.icon_pipeline);
                        pass.set_bind_group(0, &self.icon_atlas_bind_group, &[]);
                        pass.set_vertex_buffer(0, buf.slice(..));
                        pass.draw(0..6, 0..normal_modal_icon_count);
                    }
                }
                if self.modal_instance_buffer.len() > 0 {
                    if let Some(buf) = self.modal_instance_buffer.as_ref() {
                        pass.set_pipeline(&self.control_pipeline);
                        pass.set_bind_group(0, &self.control_bind_group, &[]);
                        pass.set_vertex_buffer(0, buf.slice(..));
                        pass.draw(0..6, 0..self.modal_instance_buffer.len());
                    }
                }
                if normal_modal_text_count > 0 {
                    if let Some(buf) = self.modal_text_instance_buffer.as_ref() {
                        pass.set_pipeline(&self.control_text_pipeline);
                        pass.set_bind_group(0, &self.control_text_bind_group, &[]);
                        pass.set_vertex_buffer(0, buf.slice(..));
                        pass.draw(0..6, 0..normal_modal_text_count);
                    }
                }
                if self.settings_text_instance_buffer.len() > 0 {
                    if let Some(buf) = self.settings_text_instance_buffer.as_ref() {
                        pass.set_pipeline(&self.control_text_pipeline);
                        pass.set_bind_group(0, &self.control_text_bind_group, &[]);
                        pass.set_vertex_buffer(0, buf.slice(..));
                        pass.draw(0..6, 0..self.settings_text_instance_buffer.len());
                    }
                }
            }

            // Folder child badges are a nested Liquid Glass layer over the
            // modal content. Their GPU animation uses the same time/pivot as
            // the child tiles, so the disk and × remain attached while
            // wiggling and while reorder springs move the base rect.
            self.liquid_glass
                .render_modal_badges(&self.queue, &mut encoder, &view, args.time);
            if self.modal_badge_instance_buffer.len() > 0 {
                if let Some(buf) = self.modal_badge_instance_buffer.as_ref() {
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("modal edit badge foreground pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Load,
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    pass.set_scissor_rect(
                        content_scissor.0,
                        content_scissor.1,
                        content_scissor.2,
                        content_scissor.3,
                    );
                    pass.set_pipeline(&self.control_pipeline);
                    pass.set_bind_group(0, &self.control_bind_group, &[]);
                    pass.set_vertex_buffer(0, buf.slice(..));
                    pass.draw(0..6, 0..self.modal_badge_instance_buffer.len());
                }
            }

            // Keep the pointer-attached child above every non-dragged badge.
            if self.modal_dragged_tile_instance
                || self.modal_dragged_icon_instance
                || self.modal_dragged_text_instance_count > 0
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("modal drag overlay pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                if self.modal_dragged_tile_instance && modal_tile_count > 0 {
                    let stride = std::mem::size_of::<crate::renderer::tiles::TileInstance>()
                        as wgpu::BufferAddress;
                    let offset = stride * normal_modal_tile_count as wgpu::BufferAddress;
                    pass.set_pipeline(&self.pipeline);
                    pass.set_bind_group(0, &self.uniform_bind_group, &[]);
                    pass.set_vertex_buffer(
                        0,
                        self.modal_tile_instance_buffer.buffer().slice(offset..),
                    );
                    pass.draw(0..6, 0..1);
                }
                if self.modal_dragged_icon_instance && modal_icon_count > 0 {
                    if let Some(buf) = self.modal_icon_instance_buffer.as_ref() {
                        let stride =
                            std::mem::size_of::<crate::renderer::icon_pipeline::IconInstance>()
                                as wgpu::BufferAddress;
                        let offset = stride * normal_modal_icon_count as wgpu::BufferAddress;
                        pass.set_pipeline(&self.icon_pipeline);
                        pass.set_bind_group(0, &self.icon_atlas_bind_group, &[]);
                        pass.set_vertex_buffer(0, buf.slice(offset..));
                        pass.draw(0..6, 0..1);
                    }
                }
                if self.modal_dragged_text_instance_count > 0 {
                    if let Some(buf) = self.modal_text_instance_buffer.as_ref() {
                        pass.set_pipeline(&self.control_text_pipeline);
                        pass.set_bind_group(0, &self.control_text_bind_group, &[]);
                        pass.set_vertex_buffer(0, buf.slice(..));
                        pass.draw(
                            0..6,
                            normal_modal_text_count..self.modal_text_instance_buffer.len(),
                        );
                    }
                }
            }
        }
        self.gpu_profiler.end(&mut encoder, profile_scope);

        // The context blur must see the exact pixels below the menu, including
        // top-level icons and any modal/folder content. Finish those writes,
        // copy the completed in-app target, flatten it over the desktop capture,
        // and blur that completed scene before encoding the menu itself.
        if self.liquid_glass.has_context_menu_glass()
            && self.completed_scene_cache != Some((menu_scene_key, CompletedSceneLane::ContextMenu))
        {
            self.gpu_profiler.resolve(&mut encoder);
            self.queue.submit(std::iter::once(encoder.finish()));
            self.liquid_glass.prepare_context_menu_scene_blur(
                &self.device,
                &self.queue,
                &mut self.gpu_profiler,
                &self.presentation.texture,
            );
            self.completed_scene_cache = Some((menu_scene_key, CompletedSceneLane::ContextMenu));
            encoder = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("context menu encoder"),
                });
        }

        // Composite the blurred completed scene above every lower/modal layer.
        let profile_scope = self
            .gpu_profiler
            .begin("context_menu_liquid_glass", &mut encoder);
        self.liquid_glass
            .render_context_menu_glass(&self.queue, &mut encoder, &view);
        self.gpu_profiler.end(&mut encoder, profile_scope);

        // Context-menu content pass: tiles (opaque background), ink (icons),
        // and text (labels). Drawn after modal content so the menu sits above
        // any open folder panel. Uses the same modal_clip scissor so content
        // stays within the menu's bounds.
        let profile_scope = self
            .gpu_profiler
            .begin("context_menu_content", &mut encoder);
        if self.context_menu_tile_instance_buffer.len() > 0
            || self.context_menu_icon_instance_buffer.len() > 0
            || self.context_menu_instance_buffer.len() > 0
            || self.context_menu_text_instance_buffer.len() > 0
        {
            let full_scissor = (0, 0, self.config.width.max(1), self.config.height.max(1));
            let content_scissor = self
                .context_menu_clip_rect
                .map(|rect| {
                    let x = rect.x.floor().max(0.0) as u32;
                    let y = rect.y.floor().max(0.0) as u32;
                    let max_x = rect.max_x().ceil().clamp(0.0, self.config.width as f32) as u32;
                    let max_y = rect.max_y().ceil().clamp(0.0, self.config.height as f32) as u32;
                    (
                        x.min(self.config.width.saturating_sub(1)),
                        y.min(self.config.height.saturating_sub(1)),
                        max_x.saturating_sub(x).max(1),
                        max_y.saturating_sub(y).max(1),
                    )
                })
                .unwrap_or(full_scissor);
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("context menu content pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_scissor_rect(
                    content_scissor.0,
                    content_scissor.1,
                    content_scissor.2,
                    content_scissor.3,
                );
                // Tiles (opaque background).
                if let Some(buf) = self.context_menu_tile_instance_buffer.as_ref() {
                    pass.set_pipeline(&self.pipeline);
                    pass.set_bind_group(0, &self.uniform_bind_group, &[]);
                    pass.set_vertex_buffer(0, buf.slice(..));
                    pass.draw(0..6, 0..self.context_menu_tile_instance_buffer.len());
                }
                // Icons.
                if let Some(buf) = self.context_menu_icon_instance_buffer.as_ref() {
                    pass.set_pipeline(&self.icon_pipeline);
                    pass.set_bind_group(0, &self.icon_atlas_bind_group, &[]);
                    pass.set_vertex_buffer(0, buf.slice(..));
                    pass.draw(0..6, 0..self.context_menu_icon_instance_buffer.len());
                }
                // Ink (vector icons, row backgrounds).
                if let Some(buf) = self.context_menu_instance_buffer.as_ref() {
                    pass.set_pipeline(&self.control_pipeline);
                    pass.set_bind_group(0, &self.control_bind_group, &[]);
                    pass.set_vertex_buffer(0, buf.slice(..));
                    pass.draw(0..6, 0..self.context_menu_instance_buffer.len());
                }
                // Text (labels).
                if let Some(buf) = self.context_menu_text_instance_buffer.as_ref() {
                    // Use control_text_pipeline (not text_pipeline): the grid
                    // text shader applies scroll_x and page-frame clipping,
                    // which would shift and clip menu labels. The control-text
                    // shader renders at absolute screen positions.
                    pass.set_pipeline(&self.control_text_pipeline);
                    pass.set_bind_group(0, &self.control_text_bind_group, &[]);
                    pass.set_vertex_buffer(0, buf.slice(..));
                    pass.draw(0..6, 0..self.context_menu_text_instance_buffer.len());
                }
            }
        }
        self.gpu_profiler.end(&mut encoder, profile_scope);

        self.gpu_profiler.resolve(&mut encoder);
        let submission = self.queue.submit(std::iter::once(encoder.finish()));
        self.frame_metrics.wait_for_gpu(&self.device, submission, 6);
        self.liquid_glass.begin_auto_darkness_debug_readback();

        // Debug HUD pass: drawn last, on the completed in-app view, so
        // diagnostics sit above every glass/modal layer. Reuses the
        // control-text pipeline (screen-fixed, no page-frame clip). It runs in
        // its own command buffer after the scene submit so it can `Load` the
        // presented image without disturbing the profiler's second submit.
        if self.overlay_background_instance_buffer.len() > 0
            || self.overlay_text_instance_buffer.len() > 0
        {
            let mut overlay_encoder =
                self.device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("overlay encoder"),
                    });
            {
                let mut pass = overlay_encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("debug overlay pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                // Paint a single procedural rounded rectangle per line
                // before the glyphs. This keeps contrast stable without
                // adding atlas samples or shadow copies per character.
                if let Some(buf) = self.overlay_background_instance_buffer.as_ref() {
                    pass.set_pipeline(&self.control_pipeline);
                    pass.set_bind_group(0, &self.control_bind_group, &[]);
                    pass.set_vertex_buffer(0, buf.slice(..));
                    pass.draw(0..6, 0..self.overlay_background_instance_buffer.len());
                }
                if let Some(buf) = self.overlay_text_instance_buffer.as_ref() {
                    pass.set_pipeline(&self.control_text_pipeline);
                    pass.set_bind_group(0, &self.control_text_bind_group, &[]);
                    pass.set_vertex_buffer(0, buf.slice(..));
                    pass.draw(0..6, 0..self.overlay_text_instance_buffer.len());
                }
            }
            self.queue.submit(std::iter::once(overlay_encoder.finish()));
        }

        let mut present_encoder =
            self.device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("OS presentation encoder"),
                });
        let profile_scope = self
            .gpu_profiler
            .begin_pass("surface_presentation", &mut present_encoder);
        self.presentation.present_with_timestamps(
            &mut present_encoder,
            &surface_view,
            profile_scope.timestamp_writes(),
        );
        self.gpu_profiler.end(&mut present_encoder, profile_scope);
        self.gpu_profiler.resolve(&mut present_encoder);
        let submission = self.queue.submit(std::iter::once(present_encoder.finish()));
        self.gpu_profiler.finish_frame(&self.queue);

        // Optional QA self-capture: copy the surface texture to a host-readable
        // buffer and save it as PNG. Driven by `LAUNCHPAD_QA_SHOT_FILE`.
        if let Some(path) = self.qa_shot.take() {
            self.save_frame_png(frame.texture(), path);
        }

        self.frame_metrics.mark(2);
        self.frame_metrics.wait_for_gpu(&self.device, submission, 7);
        #[cfg(target_os = "macos")]
        self.present_resident_frame(|| frame.present());
        #[cfg(not(target_os = "macos"))]
        frame.present();
        self.frame_metrics.mark(3);
        self.frame_metrics.finish();
        self.note_presentation();
    }

    /// Hash every input that can change the pixels below the context-menu /
    /// settings surfaces. When this key is unchanged between two frames, the
    /// completed-scene content is identical and its copy + flatten + blur
    /// chain can be reused instead of re-rendered.
    /// Key over the lower-scene texture inputs only (used to cache the focus
    /// veil pyramid while its content is unchanged).
    fn scene_texture_key(&self, args: &DrawArgs) -> u64 {
        let base = self.scene_base_key(args);
        let mut key = base ^ self.below_settings_epoch.wrapping_mul(0x9E37_79B9);
        key = key.wrapping_mul(0x100_0000_01b3);
        key
    }

    /// Inputs shared by every scene-content cache: glass params, backdrop
    /// capture, scroll/wiggle/drag uniforms, viewport, and frame clip.
    fn scene_base_key(&self, args: &DrawArgs) -> u64 {
        let clip = self.frame_clip;
        let values: [u64; 10] = [
            self.liquid_glass.content_epoch(),
            self.liquid_glass.capture_sequence(),
            args.scroll_x.to_bits() as u64,
            args.time.to_bits() as u64,
            args.drag_active.to_bits() as u64,
            args.drag_pos.0.to_bits() as u64,
            args.drag_pos.1.to_bits() as u64,
            args.viewport.0 as u64,
            args.viewport.1 as u64,
            u64::from(u32::from(self.liquid_glass.auto_darkness_enabled()))
                .wrapping_mul(args.time.to_bits() as u64),
        ];
        let mut key: u64 = 0xcbf2_9ce4_8422_2325;
        for value in [clip.0, clip.1, clip.2, clip.3, clip.4] {
            key ^= value.to_bits() as u64;
            key = key.wrapping_mul(0x100_0000_01b3);
        }
        for value in values.iter() {
            key ^= *value;
            key = key.wrapping_mul(0x100_0000_01b3);
        }
        key
    }

    fn scene_content_key(
        &self,
        args: &DrawArgs,
        focus: &FocusBlurParams,
        lane: CompletedSceneLane,
    ) -> u64 {
        let clip = self.frame_clip;
        let mut values: [u64; 26] = [
            self.liquid_glass.content_epoch(),
            self.liquid_glass.capture_sequence(),
            match lane {
                CompletedSceneLane::Settings => self.below_settings_epoch,
                CompletedSceneLane::ContextMenu => self.below_menu_epoch,
            },
            match lane {
                CompletedSceneLane::Settings => self.liquid_glass.settings_panel_shapes_hash(),
                CompletedSceneLane::ContextMenu => self.liquid_glass.context_menu_shapes_hash(),
            },
            args.scroll_x.to_bits() as u64,
            args.time.to_bits() as u64,
            args.drag_active.to_bits() as u64,
            args.drag_pos.0.to_bits() as u64,
            args.drag_pos.1.to_bits() as u64,
            args.viewport.0 as u64,
            args.viewport.1 as u64,
            clip.0.to_bits() as u64,
            clip.1.to_bits() as u64,
            clip.2.to_bits() as u64,
            clip.3.to_bits() as u64,
            clip.4.to_bits() as u64,
            focus.strength.to_bits() as u64,
            focus.radius.to_bits() as u64,
            focus.center[0].to_bits() as u64,
            focus.center[1].to_bits() as u64,
            focus.half_size[0].to_bits() as u64,
            focus.half_size[1].to_bits() as u64,
            // Terminators; the remaining slots are filled below.
            0,
            0,
            0,
            0,
        ];
        let mut used = 22;
        // Auto-darkness animates glass output from wall time outside the
        // model; never reuse the completed scene while it is enabled.
        if self.liquid_glass.auto_darkness_enabled() {
            values[used] = u64::MAX ^ args.time.to_bits() as u64;
            used += 1;
        }
        let mut key: u64 = 0xcbf2_9ce4_8422_2325;
        for value in values.iter().take(used) {
            key ^= *value;
            key = key.wrapping_mul(0x100_0000_01b3);
        }
        key
    }

    /// Feed the FPS tracker with the most authoritative presentation signal
    /// available on this platform.
    ///
    /// On Windows we prefer DXGI frame statistics (`SyncQPCTime`) since they
    /// reflect actual compositor scan-out; we fall back to the portable
    /// `present()`-cadence EMA when the swapchain is unavailable (e.g. the
    /// offscreen QA target, or non-DX12 backends). On all other platforms we
    /// use the portable path exclusively.
    fn note_presentation(&mut self) {
        // The offscreen QA target has no real presentation cadence; skip so
        // the reading doesn't drift on hosted runners.
        if self.surface.is_none() {
            return;
        }
        let now = std::time::Instant::now();
        #[cfg(target_os = "windows")]
        {
            if let Some(surface) = self.surface.as_ref() {
                // SAFETY: we only read the swapchain's frame statistics and
                // do not retain or destroy any handle beyond the borrow.
                let presented =
                    unsafe { crate::renderer::present_stats::last_presented_instant(surface) };
                if let Some(ts) = presented {
                    self.fps_tracker.note_dxgi(ts);
                } else {
                    self.fps_tracker.note_presented(now);
                }
            } else {
                self.fps_tracker.note_presented(now);
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            self.fps_tracker.note_presented(now);
        }
        self.last_fps = self.fps_tracker.current();
    }

    /// Copy `src` (the current surface texture) into a host buffer and write it
    /// to `path` as a PNG. Used only by the `qa_shot` QA harness; lets CI /
    /// sandboxes capture rendered frames without foreground access. See
    /// `docs/EDIT_MODE_VISUAL_QA.md` for the trigger protocol.
    fn save_frame_png(&self, src: &wgpu::Texture, path: std::path::PathBuf) {
        let w = src.width();
        let h = src.height();
        if w == 0 || h == 0 {
            return;
        }
        let bytes_per_row = w * 4;
        let padded = (bytes_per_row + 255) & !255; // wgpu requires 256-byte align
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("qa capture buffer"),
            size: (padded as u64) * (h as u64),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("qa capture encoder"),
            });
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: src,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit(std::iter::once(enc.finish()));

        let slice = buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        let _ = self.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        });
        {
            let data = slice.get_mapped_range();
            // De-pad rows into a tight RGBA buffer, then save.
            let mut pixels: Vec<u8> = Vec::with_capacity((bytes_per_row as usize) * (h as usize));
            for row in 0..h {
                let start = (row as usize) * (padded as usize);
                pixels.extend_from_slice(&data[start..start + bytes_per_row as usize]);
            }
            normalize_capture_rgba(self.surface_format, &mut pixels);
            // Reuse the `image` crate already in the dependency tree.
            if let Some(img) = image::RgbaImage::from_raw(w, h, pixels) {
                let _ = img.save(&path);
            }
        }
    }
}

fn normalize_capture_rgba(format: wgpu::TextureFormat, pixels: &mut [u8]) {
    if matches!(
        format,
        wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
    ) {
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_capture_rgba;

    #[test]
    fn qa_capture_converts_bgra_surfaces_to_png_rgba() {
        let mut pixels = [10, 20, 30, 255, 1, 2, 3, 4];
        normalize_capture_rgba(wgpu::TextureFormat::Bgra8UnormSrgb, &mut pixels);
        assert_eq!(pixels, [30, 20, 10, 255, 3, 2, 1, 4]);
    }

    #[test]
    fn qa_capture_keeps_rgba_surfaces_unchanged() {
        let mut pixels = [10, 20, 30, 255];
        normalize_capture_rgba(wgpu::TextureFormat::Rgba8UnormSrgb, &mut pixels);
        assert_eq!(pixels, [10, 20, 30, 255]);
    }
}
