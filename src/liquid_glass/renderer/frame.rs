//! Liquid Glass frame and lane render-pass orchestration.

use crate::renderer::gpu_profile::GpuProfilerState;

use super::*;

impl LiquidGlassRenderer {
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        profiler: &mut GpuProfilerState,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        scroll_x: f32,
        defer_backdrop_capture: bool,
    ) {
        if !self.params.enabled || self.base_shapes.is_empty() {
            return;
        }

        self.refresh_active_base_shapes(queue, scroll_x);
        if self.shape_count == 0 {
            return;
        }

        let render_started = Instant::now();
        let (width, height) = self.texture_size;

        let mut captured = false;
        let mut capture_time = Duration::ZERO;
        let mut upload_time = Duration::ZERO;
        if self.should_capture(defer_backdrop_capture) {
            let capture_region = self.planned_capture_region(scroll_x);
            self.capture.set_capture_region(capture_region);
            let capture_started = Instant::now();
            if let Some(gpu_frame) = self.capture.latest_frame_texture(device, width, height) {
                capture_time = capture_started.elapsed();
                match gpu_frame {
                    GpuCaptureFrame::New { texture, view } => {
                        self.backdrop_mapping = BackdropMapping::full(width, height);
                        if !self.using_gpu_backdrop {
                            eprintln!("liquid glass capture path: GPU shared texture");
                        }
                        self.bind_backdrop_view(device, &view);
                        self.gpu_backdrop_texture = Some(texture);
                        self.using_gpu_backdrop = true;
                        self.gpu_backdrop_is_copy_target = false;
                        captured = true;
                    }
                    GpuCaptureFrame::Ephemeral(frame) => {
                        let upload_started = Instant::now();
                        captured = self.copy_ephemeral_gpu_backdrop(device, queue, profiler, frame);
                        upload_time = upload_started.elapsed();
                    }
                    GpuCaptureFrame::Updated => {
                        self.backdrop_mapping = BackdropMapping::full(width, height);
                        captured = true;
                    }
                }
            } else if let Some(frame) = self.capture.latest_frame_rgba(width, height) {
                capture_time = capture_started.elapsed();
                let upload_started = Instant::now();
                let was_using_gpu = self.using_gpu_backdrop;
                if self.configure_cpu_backdrop(device, &frame) {
                    queue.write_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture: &self.backdrop_texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        &frame.pixels,
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(frame.width * 4),
                            rows_per_image: Some(frame.height),
                        },
                        wgpu::Extent3d {
                            width: frame.width,
                            height: frame.height,
                            depth_or_array_layers: 1,
                        },
                    );
                    upload_time = upload_started.elapsed();
                    if was_using_gpu {
                        eprintln!("liquid glass capture path: CPU texture upload fallback");
                    }
                    captured = true;
                }
            } else {
                capture_time = capture_started.elapsed();
            }
            self.last_capture_at = Some(Instant::now());
        }
        if captured {
            self.has_captured_backdrop = true;
            self.capture_sequence = self.capture_sequence.wrapping_add(1);
        }
        let next_status = self.capture.status();
        if next_status != self.capture_status {
            log_capture_status(&next_status);
            self.capture_status = next_status;
        }

        if self.params.auto_darkness_enabled {
            self.update_auto_darkness_uniforms(queue);
            if captured || self.backdrop_stats_dirty {
                // The 16x16 reduction is encoded into the caller's frame encoder.
                // This preserves full-rate classification without adding a queue
                // submission between capture and the visible glass pass.
                self.encode_backdrop_stats(encoder);
            }
        }

        let mut uniforms = uniforms_from_params(
            &self.params,
            self.debug,
            (width, height),
            scroll_x,
            self.shape_count,
            0.0,
            0.0,
            self.backdrop_mapping,
        );
        // The sampled backdrop is already in this pixel. Alpha is coverage,
        // not material transparency; otherwise the OS adds sharp desktop again.
        uniforms.backdrop_replacement = if self.has_captured_backdrop { 1.0 } else { 0.0 };
        queue.write_buffer(&self.uniform_buffer, 0, bytemuck::bytes_of(&uniforms));

        let global_blur = self.blur_profile(self.params.blur_radius);
        let refreshed_global_blur = should_refresh_blur(self.blur_dirty, captured)
            && !self.debug.disable_blur
            && global_blur.level_count > 0;

        // wgpu tracks texture usage scopes per render pass, so the entire
        // Dual-Kawase pyramid can run inside the caller's frame encoder with
        // no extra command encoders or queue submission.
        if refreshed_global_blur {
            queue.write_buffer(
                &self.blur_uniform_buffer,
                0,
                bytemuck::bytes_of(&BlurUniforms {
                    sample_scale: global_blur.sample_scale,
                    _pad: [0.0; 3],
                }),
            );
            encode_blur_profile(
                encoder,
                profiler,
                &self.blur_downsample_pipeline,
                &self.blur_upsample_pipeline,
                &self.blur_levels,
                &self.blur_view,
                &self.blur_down_bind_groups,
                &self.blur_up_bind_groups,
                global_blur.level_count,
                GLOBAL_BLUR_DOWN_SCOPES,
                GLOBAL_BLUR_UP_SCOPES,
            );
            self.blur_dirty = false;
        }
        let refreshed_blur = refreshed_global_blur;

        #[cfg(test)]
        let force_full = self.force_full_grid_redraw;
        #[cfg(not(test))]
        let force_full = false;
        let use_full_pass = force_full || self.params.presentation[0] < 1.0;

        let geometry_key = self.geometry_key(scroll_x);
        let refreshed_geometry = self.last_geometry_key != Some(geometry_key);
        if refreshed_geometry {
            let use_regional_culling =
                !use_full_pass && !cfg!(target_os = "windows") && self.active_base_shapes.len() > 1;
            if use_regional_culling {
                let regions =
                    geometry_regions::base_regions(&self.active_base_shapes, (width, height), true);
                let stride = std::mem::size_of::<GlassShape>();
                let alignment = device.limits().min_storage_buffer_offset_alignment as usize;
                let cache = &mut self.base_regional_cache;
                cache.packed.clear();
                cache.slices.clear();
                // Most interior cells reduce to the single FixedFrame shape;
                // store that 1-shape slice once at offset 0 and share its
                // bind group across every interior region.
                let mut frame_only_slice: Option<(u64, u64)> = None;
                for rect in regions {
                    geometry_regions::contributing_shapes_into(
                        &self.active_base_shapes,
                        scroll_x,
                        self.params.blend,
                        rect,
                        &mut cache.shape_scratch,
                    );
                    if cache.shape_scratch.is_empty() {
                        continue;
                    }
                    if cache.shape_scratch.len() == 1
                        && cache.shape_scratch[0].is_frame()
                        && self.active_base_shapes.first() == Some(&cache.shape_scratch[0])
                    {
                        let (offset, size) = frame_only_slice.unwrap_or_else(|| {
                            while cache.packed.len() * stride % alignment != 0 {
                                cache.packed.push(cache.shape_scratch[0]);
                            }
                            let offset = (cache.packed.len() * stride) as u64;
                            let size = stride as u64;
                            cache.packed.push(cache.shape_scratch[0]);
                            frame_only_slice = Some((offset, size));
                            (offset, size)
                        });
                        cache.slices.push((rect, offset, size));
                        continue;
                    }
                    while cache.packed.len() * stride % alignment != 0 {
                        cache.packed.push(cache.shape_scratch[0]);
                    }
                    let offset = (cache.packed.len() * stride) as u64;
                    let size = (cache.shape_scratch.len() * stride) as u64;
                    cache.packed.extend_from_slice(&cache.shape_scratch);
                    cache.slices.push((rect, offset, size));
                }
                if cache.packed.len() > self.base_regional_shape_capacity {
                    self.base_regional_shape_capacity =
                        next_shape_capacity(self.base_regional_shape_capacity, cache.packed.len());
                    self.base_regional_shape_buffer = create_shape_buffer_with_capacity(
                        device,
                        self.base_regional_shape_capacity,
                        "liquid glass base regional shape buffer",
                    );
                    cache.clear_bind_groups();
                }
                if !cache.packed.is_empty() {
                    queue.write_buffer(
                        &self.base_regional_shape_buffer,
                        0,
                        bytemuck::cast_slice(&cache.packed),
                    );
                }
                cache.trim_bind_groups_if_needed();
                for &(_, offset, size) in &cache.slices {
                    cache.bind_groups.entry((offset, size)).or_insert_with(|| {
                        device.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("base regional geometry"),
                            layout: &self.geometry_bind_group_layout,
                            entries: &[
                                wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: self.uniform_buffer.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 1,
                                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                        buffer: &self.base_regional_shape_buffer,
                                        offset,
                                        size: std::num::NonZeroU64::new(size),
                                    }),
                                },
                            ],
                        })
                    });
                }
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("liquid glass geometry pass"),
                    color_attachments: &[
                        Some(wgpu::RenderPassColorAttachment {
                            view: &self.geometry_view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                        Some(wgpu::RenderPassColorAttachment {
                            view: &self.geometry_tint_view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                    ],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&self.geometry_pipeline);
                let mut last_binding: Option<(u64, u64)> = None;
                for &((x, y, w, h), offset, size) in &cache.slices {
                    let key = (offset, size);
                    if last_binding != Some(key) {
                        if let Some(group) = cache.bind_groups.get(&key) {
                            pass.set_bind_group(0, group, &[]);
                            last_binding = Some(key);
                        }
                    }
                    pass.set_scissor_rect(x, y, w, h);
                    pass.draw(0..3, 0..1);
                }
            } else {
                let scissor = if use_full_pass {
                    Some((0, 0, width, height))
                } else {
                    geometry_regions::base_regions(&self.active_base_shapes, (width, height), false)
                        .into_iter()
                        .next()
                };
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("liquid glass geometry pass"),
                    color_attachments: &[
                        Some(wgpu::RenderPassColorAttachment {
                            view: &self.geometry_view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                        Some(wgpu::RenderPassColorAttachment {
                            view: &self.geometry_tint_view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                    ],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                if let Some((x, y, w, h)) = scissor {
                    pass.set_pipeline(&self.geometry_pipeline);
                    pass.set_bind_group(0, &self.geometry_bind_group, &[]);
                    pass.set_scissor_rect(x, y, w, h);
                    pass.draw(0..3, 0..1);
                }
            }
            self.last_geometry_key = Some(geometry_key);
        }

        let final_scissor = if use_full_pass || self.debug.flags() != 0 {
            Some((0, 0, width, height))
        } else {
            geometry_regions::base_regions(&self.active_base_shapes, (width, height), false)
                .into_iter()
                .next()
        };
        if let Some((x, y, w, h)) = final_scissor {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("liquid glass final pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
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
            pass.set_pipeline(&self.final_pipeline);
            pass.set_bind_group(0, &self.final_bind_group, &[]);
            if !use_full_pass && self.debug.flags() == 0 {
                pass.set_scissor_rect(x, y, w, h);
            }
            pass.draw(0..3, 0..1);
        }

        // Opt-in debug readback only. The tiny copy is mapped asynchronously
        // after submission, so displaying the value never waits on the GPU.
        self.encode_auto_darkness_debug_readback(encoder);

        let _ = device;
        self.stats.record(
            captured,
            refreshed_blur,
            refreshed_geometry.then_some(self.shape_count),
            capture_time,
            upload_time,
            render_started.elapsed(),
        );
    }

    /// Render glass nested inside the grid page after opaque tile fills and
    /// before icons/text. A separate SDF field keeps inner boundaries from
    /// being swallowed by the page frame's union.
    pub fn render_grid_overlay(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        scroll_x: f32,
        time: f32,
    ) {
        if !self.params.enabled || self.grid_overlay_shapes.is_empty() {
            return;
        }

        // Keep all launch-transformed shapes until presentation settles.
        // Outside that transition, exclude only shapes too far outside the
        // viewport to affect even the worst-case sequence of smooth unions.
        #[cfg(test)]
        let force_full = self.force_full_grid_redraw;
        #[cfg(not(test))]
        let force_full = false;
        // Positive distances can carry influence through successive unions;
        // bound that chain by one blend radius per shape, not only its outline.
        let padding =
            self.params.blend.max(0.0) * (1.0 + self.grid_overlay_shapes.len() as f32) + 3.0;
        self.grid_shape_scratch.clear();
        self.grid_shape_scratch
            .extend(self.grid_overlay_shapes.iter().copied().filter(|shape| {
                if force_full
                    || cfg!(target_os = "windows")
                    || self.params.presentation[0] < 1.0
                    || shape.is_clip_only()
                    || shape.is_frame()
                {
                    return true;
                }
                let bounds = shape.screen_bounds(scroll_x);
                bounds[2] >= -padding
                    && bounds[3] >= -padding
                    && bounds[0] <= self.texture_size.0 as f32 + padding
                    && bounds[1] <= self.texture_size.1 as f32 + padding
            }));
        // Metal readback stays within one RGBA8 unit with CPU-resolved motion.
        // Keep Windows on its original shader math. Regional union reduction
        // there also changes edge rounding even without CPU-resolved motion.
        // Both backends retain geometry caching and bounded scissor coverage.
        if !force_full && cfg!(target_os = "macos") {
            for shape in &mut self.grid_shape_scratch {
                if matches!(shape.shape_type, 4..=6) {
                    let wave = ((time + shape.motion[2]) * 8.0).sin();
                    let (sin, cos) = (wave * 0.06).sin_cos();
                    shape.motion_resolved = 1;
                    shape.resolved_motion = [cos, sin, wave.abs() * 2.0];
                }
            }
        }
        if self.grid_shape_scratch != self.active_grid_shapes
            || self.grid_shape_scratch.len() != self.grid_overlay_shape_count as usize
        {
            std::mem::swap(&mut self.active_grid_shapes, &mut self.grid_shape_scratch);
            self.grid_overlay_shape_count = self.active_grid_shapes.len() as u32;
            self.grid_geometry_uniforms = None;
        }

        let (width, height) = self.texture_size;
        let mut uniforms = uniforms_from_params(
            &self.params,
            self.debug,
            (width, height),
            scroll_x,
            self.grid_overlay_shape_count,
            time,
            0.0,
            self.backdrop_mapping,
        );
        // Presentation is an extra transform on the existing scrolling/edit
        // geometry, scoped to closed folders. Modal/drag/control lanes retain
        // their ordinary transform and only share the window fade.
        uniforms.presentation_grid = 1;
        queue.write_buffer(
            &self.grid_overlay_uniform_buffer,
            0,
            bytemuck::bytes_of(&uniforms),
        );

        let reuse_geometry = self
            .grid_geometry_uniforms
            .as_ref()
            .is_some_and(|previous| bytemuck::bytes_of(previous) == bytemuck::bytes_of(&uniforms));
        if !reuse_geometry || force_full {
            let regions = if force_full || self.params.presentation[0] < 1.0 {
                vec![(0, 0, width, height)]
            } else {
                geometry_regions::regions(
                    &self.active_grid_shapes,
                    scroll_x,
                    self.params.blend,
                    self.texture_size,
                )
            };
            let stride = std::mem::size_of::<GlassShape>();
            let alignment = device.limits().min_storage_buffer_offset_alignment as usize;
            let keep_full_union =
                force_full || cfg!(target_os = "windows") || self.params.presentation[0] < 1.0;
            let cache = &mut self.grid_regional_cache;
            cache.packed.clear();
            cache.slices.clear();
            for rect in regions {
                // On Windows preserve every sequential union operation: even
                // mix(b, a, 1) can round differently from a in shader codegen.
                // The strict GPU reference, not algebra alone, is authoritative.
                if keep_full_union && !cache.packed.is_empty() {
                    // Every region uses the same immutable shape range. Upload
                    // it once instead of duplicating it for each Windows band.
                    cache
                        .slices
                        .push((rect, 0, (self.active_grid_shapes.len() * stride) as u64));
                    continue;
                }
                if keep_full_union {
                    cache.shape_scratch.clear();
                    cache
                        .shape_scratch
                        .extend_from_slice(&self.active_grid_shapes);
                } else {
                    geometry_regions::contributing_shapes_into(
                        &self.active_grid_shapes,
                        scroll_x,
                        self.params.blend,
                        rect,
                        &mut cache.shape_scratch,
                    );
                }
                if cache.shape_scratch.is_empty() {
                    continue;
                }
                while cache.packed.len() * stride % alignment != 0 {
                    cache.packed.push(cache.shape_scratch[0]);
                }
                let offset = (cache.packed.len() * stride) as u64;
                let size = (cache.shape_scratch.len() * stride) as u64;
                cache.packed.extend_from_slice(&cache.shape_scratch);
                cache.slices.push((rect, offset, size));
            }
            if cache.packed.len() > self.grid_overlay_shape_capacity {
                self.grid_overlay_shape_capacity =
                    next_shape_capacity(self.grid_overlay_shape_capacity, cache.packed.len());
                self.grid_overlay_shape_buffer = create_shape_buffer_with_capacity(
                    device,
                    self.grid_overlay_shape_capacity,
                    "grid regional shapes",
                );
                cache.clear_bind_groups();
            }
            if !cache.packed.is_empty() {
                queue.write_buffer(
                    &self.grid_overlay_shape_buffer,
                    0,
                    bytemuck::cast_slice(&cache.packed),
                );
            }
            // Separate binding ranges make arrayLength expose exactly this
            // region's shapes. Reuse bind groups across frames for the same
            // `(offset, size)` range so steady scrolling/wiggle creates zero
            // new bind groups per frame.
            cache.trim_bind_groups_if_needed();
            for &(_, offset, size) in &cache.slices {
                cache.bind_groups.entry((offset, size)).or_insert_with(|| {
                    device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("grid regional geometry"),
                        layout: &self.geometry_bind_group_layout,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: self.grid_overlay_uniform_buffer.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                    buffer: &self.grid_overlay_shape_buffer,
                                    offset,
                                    size: std::num::NonZeroU64::new(size),
                                }),
                            },
                        ],
                    })
                });
            }
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("liquid glass grid overlay geometry pass"),
                color_attachments: &[
                    Some(wgpu::RenderPassColorAttachment {
                        view: &self.overlay_geometry_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                    Some(wgpu::RenderPassColorAttachment {
                        view: &self.overlay_tint_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                ],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.geometry_pipeline);
            let mut last_binding: Option<(u64, u64)> = None;
            for &((x, y, w, h), offset, size) in &cache.slices {
                let key = (offset, size);
                if last_binding != Some(key) {
                    if let Some(group) = cache.bind_groups.get(&key) {
                        pass.set_bind_group(0, group, &[]);
                        last_binding = Some(key);
                    }
                }
                pass.set_scissor_rect(x, y, w, h);
                pass.draw(0..3, 0..1);
            }
            self.grid_geometry_uniforms = Some(uniforms);
        }

        let final_scissor =
            if force_full || self.params.presentation[0] < 1.0 || self.debug.flags() != 0 {
                Some((0, 0, width, height))
            } else {
                geometry_regions::bounding_scissor(
                    &self.active_grid_shapes,
                    scroll_x,
                    self.params.blend,
                    0.0,
                    (width, height),
                )
            };
        if let Some((x, y, w, h)) = final_scissor {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("liquid glass grid overlay final pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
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
            pass.set_pipeline(&self.final_pipeline);
            pass.set_bind_group(0, &self.grid_overlay_final_bind_group, &[]);
            if !force_full && self.params.presentation[0] >= 1.0 && self.debug.flags() == 0 {
                pass.set_scissor_rect(x, y, w, h);
            }
            pass.draw(0..3, 0..1);
        }
    }

    /// Render the lifted folder's Liquid Glass after normal grid content and
    /// badges, but immediately before the dragged tile/icon pass. This lane
    /// owns a separate SDF field, so it cannot merge with closed folders in
    /// the grid-overlay lane.
    pub fn render_drag_overlay(
        &mut self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        time: f32,
    ) {
        if !self.params.enabled || self.drag_overlay_shape_count == 0 {
            return;
        }

        self.grid_geometry_uniforms = None;
        let (width, height) = self.texture_size;
        #[cfg(test)]
        let force_full = self.force_full_grid_redraw;
        #[cfg(not(test))]
        let force_full = false;
        let scissor = if force_full {
            Some((0, 0, width, height))
        } else {
            geometry_regions::bounding_scissor(
                &self.drag_overlay_shapes,
                0.0,
                self.params.blend,
                0.0,
                (width, height),
            )
        };
        let uniforms = uniforms_from_params(
            &self.params,
            self.debug,
            (width, height),
            0.0,
            self.drag_overlay_shape_count,
            time,
            0.0,
            self.backdrop_mapping,
        );
        queue.write_buffer(
            &self.drag_overlay_uniform_buffer,
            0,
            bytemuck::bytes_of(&uniforms),
        );

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("liquid glass drag overlay geometry pass"),
                color_attachments: &[
                    Some(wgpu::RenderPassColorAttachment {
                        view: &self.overlay_geometry_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                    Some(wgpu::RenderPassColorAttachment {
                        view: &self.overlay_tint_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                ],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if let Some((x, y, w, h)) = scissor {
                pass.set_pipeline(&self.geometry_pipeline);
                pass.set_bind_group(0, &self.drag_overlay_geometry_bind_group, &[]);
                pass.set_scissor_rect(x, y, w, h);
                pass.draw(0..3, 0..1);
            }
        }

        if scissor.is_some() || self.debug.flags() != 0 {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("liquid glass drag overlay final pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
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
            pass.set_pipeline(&self.final_pipeline);
            pass.set_bind_group(0, &self.drag_overlay_final_bind_group, &[]);
            if self.debug.flags() == 0 {
                if let Some((x, y, w, h)) = scissor {
                    pass.set_scissor_rect(x, y, w, h);
                }
            }
            pass.draw(0..3, 0..1);
        }
    }

    pub fn render_badges(
        &mut self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        scroll_x: f32,
        time: f32,
    ) {
        if !self.params.enabled || self.badge_shapes.is_empty() {
            return;
        }

        self.refresh_active_badge_shapes(queue, scroll_x);
        // A clip-only shape cannot produce any glass by itself.
        if self.badge_shape_count <= 1 {
            return;
        }

        self.grid_geometry_uniforms = None;
        let (width, height) = self.texture_size;
        let uniforms = uniforms_from_params(
            &self.params,
            self.debug,
            (width, height),
            scroll_x,
            self.badge_shape_count,
            time,
            0.0,
            self.backdrop_mapping,
        );
        queue.write_buffer(&self.badge_uniform_buffer, 0, bytemuck::bytes_of(&uniforms));

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("liquid glass badge geometry pass"),
                color_attachments: &[
                    Some(wgpu::RenderPassColorAttachment {
                        view: &self.overlay_geometry_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                    Some(wgpu::RenderPassColorAttachment {
                        view: &self.overlay_tint_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                ],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.badge_geometry_pipeline);
            pass.set_bind_group(0, &self.badge_geometry_bind_group, &[]);
            // Index zero is the page clip; each remaining instance is one
            // tightly bounded badge quad.
            pass.draw(0..6, 1..self.badge_shape_count);
        }

        let badge_scissor = if self.debug.flags() != 0 {
            Some((0, 0, width, height))
        } else {
            geometry_regions::bounding_scissor(
                &self.active_badge_shapes,
                scroll_x,
                self.params.blend,
                0.0,
                (width, height),
            )
        };
        if let Some((x, y, w, h)) = badge_scissor {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("liquid glass badge final pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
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
            pass.set_pipeline(&self.final_pipeline);
            pass.set_bind_group(0, &self.badge_final_bind_group, &[]);
            if self.debug.flags() == 0 {
                pass.set_scissor_rect(x, y, w, h);
            }
            pass.draw(0..3, 0..1);
        }
    }

    pub fn render_modal_badges(
        &mut self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        time: f32,
    ) {
        if !self.params.enabled || self.modal_badge_shape_count == 0 {
            return;
        }

        self.grid_geometry_uniforms = None;
        let (width, height) = self.texture_size;
        let scissor = geometry_regions::bounding_scissor(
            &self.modal_badge_shapes,
            0.0,
            self.params.blend,
            0.0,
            (width, height),
        );
        let uniforms = uniforms_from_params(
            &self.params,
            self.debug,
            (width, height),
            0.0,
            self.modal_badge_shape_count,
            time,
            0.0,
            self.backdrop_mapping,
        );
        queue.write_buffer(
            &self.modal_badge_uniform_buffer,
            0,
            bytemuck::bytes_of(&uniforms),
        );

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("liquid glass modal badge geometry pass"),
                color_attachments: &[
                    Some(wgpu::RenderPassColorAttachment {
                        view: &self.overlay_geometry_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                    Some(wgpu::RenderPassColorAttachment {
                        view: &self.overlay_tint_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                ],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if let Some((x, y, w, h)) = scissor {
                pass.set_pipeline(&self.geometry_pipeline);
                pass.set_bind_group(0, &self.modal_badge_geometry_bind_group, &[]);
                pass.set_scissor_rect(x, y, w, h);
                pass.draw(0..3, 0..1);
            }
        }

        if scissor.is_some() || self.debug.flags() != 0 {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("liquid glass modal badge final pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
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
            pass.set_pipeline(&self.final_pipeline);
            pass.set_bind_group(0, &self.modal_badge_final_bind_group, &[]);
            if self.debug.flags() == 0 {
                if let Some((x, y, w, h)) = scissor {
                    pass.set_scissor_rect(x, y, w, h);
                }
            }
            pass.draw(0..3, 0..1);
        }
    }

    pub fn render_control(
        &mut self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
    ) {
        if !self.params.enabled {
            return;
        }
        if self.control_shape_count == 0 {
            return;
        }

        let (width, height) = self.texture_size;
        // Compute max activation from control shapes for interactive glass.
        let control_activation = self
            .control_shapes
            .iter()
            .map(|s| s.activation)
            .fold(0.0f32, f32::max);
        let uniforms = uniforms_from_params(
            &self.params,
            self.debug,
            (width, height),
            0.0,
            self.control_shape_count,
            0.0,
            control_activation,
            self.backdrop_mapping,
        );
        queue.write_buffer(
            &self.control_uniform_buffer,
            0,
            bytemuck::bytes_of(&uniforms),
        );

        // Caching: skip geometry pass when shapes + params are unchanged,
        // matching the base pass geometry_key pattern.
        let current_key = self
            .last_control_geometry_key
            .wrapping_add((width as u64) << 32 | height as u64)
            .wrapping_add(self.params.thickness.to_bits() as u64)
            .wrapping_add(self.params.refractive_index.to_bits() as u64)
            .wrapping_add(self.params.blend.to_bits() as u64);
        let scissor = geometry_regions::bounding_scissor(
            &self.control_shapes,
            0.0,
            self.params.blend,
            0.0,
            (width, height),
        );
        let geometry_changed = current_key != self.control_geometry_rendered_key;
        if geometry_changed {
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("liquid glass control geometry pass"),
                    color_attachments: &[
                        Some(wgpu::RenderPassColorAttachment {
                            view: &self.control_geometry_view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                        Some(wgpu::RenderPassColorAttachment {
                            view: &self.control_tint_view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                    ],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                if let Some((x, y, w, h)) = scissor {
                    pass.set_pipeline(&self.geometry_pipeline);
                    pass.set_bind_group(0, &self.control_geometry_bind_group, &[]);
                    pass.set_scissor_rect(x, y, w, h);
                    pass.draw(0..3, 0..1);
                }
            }
            self.control_geometry_rendered_key = current_key;
        }

        if scissor.is_some() || self.debug.flags() != 0 {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("liquid glass control final pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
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
            pass.set_pipeline(&self.final_pipeline);
            pass.set_bind_group(0, &self.control_final_bind_group, &[]);
            if self.debug.flags() == 0 {
                if let Some((x, y, w, h)) = scissor {
                    pass.set_scissor_rect(x, y, w, h);
                }
            }
            pass.draw(0..3, 0..1);
        }
    }

    /// Render settings-panel control glass after the panel surface. The
    /// settings thumb lenses use a completed scene that includes the current
    /// toggle track, so the green/white underlay remains visible through the
    /// transparent lens.
    pub fn render_settings_controls(
        &mut self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
    ) {
        if !self.params.enabled || self.settings_control_shape_count == 0 {
            return;
        }

        let (width, height) = self.texture_size;
        let control_activation = self
            .settings_control_shapes
            .iter()
            .map(|shape| shape.activation)
            .fold(0.0f32, f32::max);
        let mut uniforms = uniforms_from_params(
            &self.params,
            self.debug,
            (width, height),
            0.0,
            self.settings_control_shape_count,
            0.0,
            control_activation,
            self.backdrop_mapping,
        );
        // A pressed toggle is a transparent lens over the already-composited
        // track. Do not feed it the panel's completed-scene blur: that turns
        // the green/white track into a milky white pill and hides the colour
        // change the lens is meant to reveal.
        uniforms.blur_radius = 0.0;
        // Scale the rim to this small lens instead of using page-panel optics.
        uniforms.thickness = self
            .settings_control_shapes
            .iter()
            .map(|shape| shape.size[1] * 0.12)
            .fold(f32::INFINITY, f32::min)
            .clamp(1.0, 6.0);
        uniforms.max_displacement = uniforms.thickness * 10.0;
        // Settings Toggle lenses are interactive controls, not part of the
        // panel's replacement/darkness treatment. Preserve their transparent
        // backdrop so the captured track and desktop remain visible through it.
        uniforms.backdrop_replacement = 0.0;
        uniforms.auto_darkness_enabled = 0;
        uniforms.glass_darkness = 0.0;
        queue.write_buffer(
            &self.settings_control_uniform_buffer,
            0,
            bytemuck::bytes_of(&uniforms),
        );

        #[cfg(test)]
        let force_full = self.force_full_grid_redraw;
        #[cfg(not(test))]
        let force_full = false;
        let scissor = if force_full {
            Some((0, 0, width, height))
        } else {
            geometry_regions::bounding_scissor(
                &self.settings_control_shapes,
                0.0,
                self.params.blend,
                0.0,
                (width, height),
            )
        };
        if self.settings_control_geometry_dirty || force_full {
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("liquid glass settings control geometry pass"),
                    color_attachments: &[
                        Some(wgpu::RenderPassColorAttachment {
                            view: &self.settings_control_geometry_view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                        Some(wgpu::RenderPassColorAttachment {
                            view: &self.settings_control_tint_view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                    ],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                if let Some((x, y, w, h)) = scissor {
                    pass.set_pipeline(&self.geometry_pipeline);
                    pass.set_bind_group(0, &self.settings_control_geometry_bind_group, &[]);
                    pass.set_scissor_rect(x, y, w, h);
                    pass.draw(0..3, 0..1);
                }
            }
            self.settings_control_geometry_dirty = false;
        }

        if let Some((x, y, w, h)) = scissor {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("liquid glass settings control final pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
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
            pass.set_pipeline(&self.settings_control_final_pipeline);
            pass.set_bind_group(0, &self.settings_control_final_bind_group, &[]);
            if !force_full {
                pass.set_scissor_rect(x, y, w, h);
            }
            pass.draw(0..3, 0..1);
        }
    }

    /// Render the settings/folder modal glass from the shared modal-shape
    /// buffer. Settings uses the completed-scene bind group; folders use their
    /// ordinary backdrop path so they do not sample an unprepared settings
    /// capture.
    pub fn render_settings_panel(
        &mut self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
    ) {
        if !self.params.enabled {
            return;
        }
        if self.settings_panel_shape_count == 0 {
            return;
        }

        let (width, height) = self.texture_size;
        #[cfg(test)]
        let force_full = self.force_full_grid_redraw;
        #[cfg(not(test))]
        let force_full = false;
        let mut uniforms = uniforms_from_params(
            &self.params,
            self.debug,
            (width, height),
            0.0,
            self.settings_panel_shape_count,
            0.0,
            0.0,
            self.backdrop_mapping,
        );
        if self.settings_panel_completed_scene_enabled && !self.debug.disable_blur {
            uniforms.blur_radius = self
                .settings_panel_blur_radius
                .unwrap_or(self.params.blur_radius);
        }
        if self.settings_panel_completed_scene_enabled {
            uniforms.backdrop_replacement = self.settings_panel_backdrop_replacement;
            uniforms.glass_darkness = self.settings_panel_glass_darkness;
            // The completed scene already contains lower-layer darkening.
            // Keep folder panels on the inherited automatic-darkness path.
            uniforms.auto_darkness_enabled = 0;
        }
        queue.write_buffer(
            &self.settings_panel_uniform_buffer,
            0,
            bytemuck::bytes_of(&uniforms),
        );

        let scissor = if force_full {
            Some((0, 0, width, height))
        } else {
            geometry_regions::bounding_scissor(
                &self.settings_panel_shapes,
                0.0,
                self.params.blend,
                0.0,
                (width, height),
            )
        };
        let geometry_key = [
            uniforms.thickness,
            uniforms.refractive_index,
            uniforms.blend,
            uniforms.max_displacement,
            uniforms.glass_color[0],
            uniforms.glass_color[1],
            uniforms.glass_color[2],
            uniforms.glass_color[3],
        ];
        let reuse_geometry = !force_full && self.modal_geometry_key == Some(geometry_key);
        if !reuse_geometry {
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("liquid glass settings panel geometry pass"),
                    color_attachments: &[
                        Some(wgpu::RenderPassColorAttachment {
                            view: &self.modal_geometry_view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                        Some(wgpu::RenderPassColorAttachment {
                            view: &self.modal_tint_view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                    ],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                if let Some((x, y, w, h)) = scissor {
                    pass.set_pipeline(&self.geometry_pipeline);
                    pass.set_bind_group(0, &self.settings_panel_geometry_bind_group, &[]);
                    pass.set_scissor_rect(x, y, w, h);
                    pass.draw(0..3, 0..1);
                }
            }
            self.modal_geometry_key = Some(geometry_key);
            #[cfg(test)]
            {
                self.modal_geometry_passes += 1;
            }
        }

        if scissor.is_some() || self.debug.flags() != 0 {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("liquid glass settings panel final pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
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
            pass.set_pipeline(&self.final_pipeline);
            let final_bind_group = if self.settings_panel_completed_scene_enabled {
                &self.settings_panel_final_bind_group
            } else {
                &self.modal_final_bind_group
            };
            pass.set_bind_group(0, final_bind_group, &[]);
            if !force_full && self.debug.flags() == 0 {
                if let Some((x, y, w, h)) = scissor {
                    pass.set_scissor_rect(x, y, w, h);
                }
            }
            pass.draw(0..3, 0..1);
        }
    }

    pub fn has_settings_control_glass(&self) -> bool {
        self.params.enabled && self.settings_control_shape_count > 0
    }

    pub fn has_context_menu_glass(&self) -> bool {
        self.params.enabled && self.context_menu_shape_count > 0
    }

    pub fn has_settings_panel_glass(&self) -> bool {
        self.params.enabled
            && self.settings_panel_completed_scene_enabled
            && self.settings_panel_shape_count > 0
    }

    /// Prepare the bottom capsule and gear from the completed lower in-app scene.
    /// Interaction glass remains on its existing translucent lane.
    pub fn prepare_bottom_bar_scene_blur(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        profiler: &mut GpuProfilerState,
        pre_bar_scene: &wgpu::Texture,
    ) {
        if !self.has_bottom_bar_glass() || !self.has_captured_backdrop {
            return;
        }
        let bounds = completed_scene_screen_bounds(
            self.bottom_bar_shapes(),
            self.texture_size.0,
            self.texture_size.1,
        );
        self.prepare_completed_scene_blur(
            device,
            queue,
            profiler,
            pre_bar_scene,
            self.params.blur_radius,
            bounds,
        );
    }

    /// Capture every layer already rendered to the transparent swapchain,
    /// flatten it over the real desktop capture, then build the menu's blur.
    /// This must run after modal content and before `render_context_menu_glass`.
    pub fn prepare_context_menu_scene_blur(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        profiler: &mut GpuProfilerState,
        pre_menu_scene: &wgpu::Texture,
    ) {
        if !self.has_context_menu_glass() {
            return;
        }
        let bounds = completed_scene_screen_bounds(
            &self.context_menu_shapes,
            self.texture_size.0,
            self.texture_size.1,
        );
        self.prepare_completed_scene_blur(
            device,
            queue,
            profiler,
            pre_menu_scene,
            self.context_menu_blur_radius
                .unwrap_or(self.params.blur_radius),
            bounds,
        );
    }

    /// Capture the completed scene immediately below the settings surface and
    /// build the same full-resolution blur used by the context menu.
    pub fn prepare_settings_panel_scene_blur(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        profiler: &mut GpuProfilerState,
        pre_settings_scene: &wgpu::Texture,
    ) {
        if !self.has_settings_panel_glass() {
            return;
        }
        let bounds = completed_scene_screen_bounds(
            &self.settings_panel_shapes,
            self.texture_size.0,
            self.texture_size.1,
        );
        self.prepare_completed_scene_blur(
            device,
            queue,
            profiler,
            pre_settings_scene,
            self.settings_panel_blur_radius
                .unwrap_or(self.params.blur_radius),
            bounds,
        );
    }

    /// Capture the scene immediately below the interactive settings thumbs.
    /// This checkpoint is deliberately later than the settings underlay pass,
    /// so the switch track itself participates in the lens backdrop.
    pub fn prepare_settings_control_scene(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        pre_settings_control_scene: &wgpu::Texture,
    ) {
        if !self.has_settings_control_glass() {
            return;
        }
        // The settings/menu completed-scene cache must never be overwritten
        // by the post-track checkpoint. No blur/flatten pass is needed here.
        // `fs_toggle` refracts by at most 2.5 px around each thumb, so copying
        // only the padded thumb ROI avoids full-viewport copies on 4K displays.
        #[cfg(test)]
        let force_full = self.force_full_grid_redraw;
        #[cfg(not(test))]
        let force_full = false;
        let copy_rect = if force_full {
            Some((0, 0, self.texture_size.0, self.texture_size.1))
        } else {
            geometry_regions::bounding_scissor(
                &self.settings_control_shapes,
                0.0,
                self.params.blend,
                16.0,
                self.texture_size,
            )
        };
        let Some((x, y, w, h)) = copy_rect else {
            return;
        };
        encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo {
                texture: pre_settings_control_scene,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyTextureInfo {
                texture: &self.settings_control_scene_texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
    }

    fn prepare_completed_scene_blur(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        profiler: &mut GpuProfilerState,
        pre_scene: &wgpu::Texture,
        blur_radius: f32,
        screen_bounds: Option<[f32; 4]>,
    ) {
        let (viewport_width, viewport_height) = self.texture_size;
        let roi = self.completed_scene_roi(screen_bounds, blur_radius);
        queue.write_buffer(
            &self.context_menu_flatten_uniform_buffer,
            0,
            bytemuck::bytes_of(&SceneFlattenUniforms {
                viewport: [viewport_width as f32, viewport_height as f32],
                backdrop_origin: [
                    self.backdrop_mapping.region.x as f32,
                    self.backdrop_mapping.region.y as f32,
                ],
                backdrop_extent: [
                    self.backdrop_mapping.region.width as f32,
                    self.backdrop_mapping.region.height as f32,
                ],
                _pad: [0.0; 2],
            }),
        );

        let profile = self.blur_profile(blur_radius);
        let run_blur = !self.debug.disable_blur && profile.level_count > 0;
        if run_blur {
            queue.write_buffer(
                &self.context_menu_blur_uniform_buffer,
                0,
                bytemuck::bytes_of(&BlurUniforms {
                    sample_scale: profile.sample_scale,
                    _pad: [0.0; 3],
                }),
            );
        }

        // Encode copy + flatten + Dual-Kawase pyramid into a single command
        // encoder instead of 8 separate encoders and timestamp resolves.
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("liquid glass completed-scene blur encoder"),
        });
        let copy_scope = profiler.begin("completed_scene_copy", &mut encoder);
        encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo {
                texture: pre_scene,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: roi.copy.0,
                    y: roi.copy.1,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyTextureInfo {
                texture: &self.context_menu_scene_texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: roi.copy.0,
                    y: roi.copy.1,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d {
                width: roi.copy.2,
                height: roi.copy.3,
                depth_or_array_layers: 1,
            },
        );
        profiler.end(&mut encoder, copy_scope);

        let flatten_scope = profiler.begin_pass("completed_scene_flatten", &mut encoder);
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("liquid glass context menu scene flatten pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.context_menu_source_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: flatten_scope.timestamp_writes(),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_scissor_rect(roi.blur.0, roi.blur.1, roi.blur.2, roi.blur.3);
            pass.set_pipeline(&self.context_menu_flatten_pipeline);
            pass.set_bind_group(0, &self.context_menu_flatten_bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        profiler.end(&mut encoder, flatten_scope);

        if run_blur {
            encode_blur_profile(
                &mut encoder,
                profiler,
                &self.blur_downsample_pipeline,
                &self.blur_upsample_pipeline,
                &self.blur_levels,
                &self.context_menu_blur_view,
                &self.context_menu_blur_down_bind_groups,
                &self.context_menu_blur_up_bind_groups,
                profile.level_count,
                COMPLETED_BLUR_DOWN_SCOPES,
                COMPLETED_BLUR_UP_SCOPES,
            );
        }
        profiler.resolve(&mut encoder);
        queue.submit(std::iter::once(encoder.finish()));
    }

    /// Compute the region-of-interest rectangles for a completed-scene chain
    /// so the copy and flatten passes only touch pixels the lane's glass can
    /// sample, instead of the whole frame on every open frame.
    fn completed_scene_roi(
        &self,
        screen_bounds: Option<[f32; 4]>,
        blur_radius: f32,
    ) -> CompletedSceneRoi {
        let (viewport_width, viewport_height) = self.texture_size;
        let texture_size = (
            self.backdrop_mapping.texture_size.0.max(1),
            self.backdrop_mapping.texture_size.1.max(1),
        );
        let region = &self.backdrop_mapping.region;

        let full = CompletedSceneRoi {
            copy: (0, 0, viewport_width, viewport_height),
            blur: (0, 0, texture_size.0, texture_size.1),
        };
        let Some(bounds) = screen_bounds else {
            return full;
        };

        // The final glass shader samples the blurred scene beyond the shape
        // bounds (refraction, reflection, chromatic split); the capture-region
        // padding models that reach for the same shaders.
        let pad = capture_sampling_padding(
            &self.params,
            blur_radius,
            self.debug,
            viewport_width,
            viewport_height,
        );
        let screen = [
            bounds[0] - pad,
            bounds[1] - pad,
            bounds[2] + pad,
            bounds[3] + pad,
        ];

        // Map into capture-texture space and grow by the dual-Kawase kernel
        // reach so texels near the shapes see the same neighborhood a
        // full-frame blur would give them. The pyramid passes themselves stay
        // full-frame (scissored fullscreen passes proved unreliable on this
        // wgpu/Metal combination), so this padding protects the scissored
        // flatten pass feeding them.
        let scale_x = texture_size.0 as f32 / region.width.max(1) as f32;
        let scale_y = texture_size.1 as f32 / region.height.max(1) as f32;
        let profile = self.blur_profile(blur_radius);
        let blur_enabled = !self.debug.disable_blur && profile.level_count > 0;
        let kernel_pad = if blur_enabled {
            (profile.sample_scale.max(1.0) * 48.0).ceil() as u32 + 8
        } else {
            2
        };
        let capture_min_x = (screen[0] - region.x as f32) * scale_x - kernel_pad as f32;
        let capture_min_y = (screen[1] - region.y as f32) * scale_y - kernel_pad as f32;
        let capture_max_x = (screen[2] - region.x as f32) * scale_x + kernel_pad as f32;
        let capture_max_y = (screen[3] - region.y as f32) * scale_y + kernel_pad as f32;

        // 16 px alignment keeps the flatten pass on the same sampling phase a
        // full-frame pass would use, so written texels stay identical.
        const ALIGN: u32 = 16;
        let x = ((capture_min_x.max(0.0).floor() as u32) / ALIGN) * ALIGN;
        let y = ((capture_min_y.max(0.0).floor() as u32) / ALIGN) * ALIGN;
        let right = ((capture_max_x.clamp(0.0, texture_size.0 as f32).ceil() as u32)
            .div_ceil(ALIGN)
            * ALIGN)
            .min(texture_size.0);
        let bottom = ((capture_max_y.clamp(0.0, texture_size.1 as f32).ceil() as u32)
            .div_ceil(ALIGN)
            * ALIGN)
            .min(texture_size.1);
        let blur = (
            x.min(texture_size.0 - 1),
            y.min(texture_size.1 - 1),
            right.saturating_sub(x).max(1),
            bottom.saturating_sub(y).max(1),
        );

        // The flatten pass reads the pre-scene surface exactly where its
        // scissored capture pixels map, so copy at least that inverse mapping.
        let inv_x = |cx: f32| region.x as f32 + cx / texture_size.0 as f32 * region.width as f32;
        let inv_y = |cy: f32| region.y as f32 + cy / texture_size.1 as f32 * region.height as f32;
        let copy_x = inv_x(blur.0 as f32)
            .floor()
            .clamp(0.0, viewport_width.saturating_sub(1) as f32) as u32;
        let copy_y = inv_y(blur.1 as f32)
            .floor()
            .clamp(0.0, viewport_height.saturating_sub(1) as f32) as u32;
        let copy_right = (inv_x((blur.0 + blur.2) as f32)
            .ceil()
            .clamp(1.0, viewport_width as f32) as u32)
            .max(copy_x + 1);
        let copy_bottom = (inv_y((blur.1 + blur.3) as f32)
            .ceil()
            .clamp(1.0, viewport_height as f32) as u32)
            .max(copy_y + 1);
        let copy = (
            copy_x,
            copy_y,
            copy_right.saturating_sub(copy_x).min(viewport_width),
            copy_bottom.saturating_sub(copy_y).min(viewport_height),
        );

        CompletedSceneRoi { copy, blur }
    }

    /// Render the context-menu glass. Drawn after the modal/settings glass so
    /// it composites above an open folder panel, but isolated in its own SDF
    /// field so the two never smooth-union together.
    pub fn render_context_menu_glass(
        &mut self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
    ) {
        if !self.params.enabled {
            return;
        }
        if self.context_menu_shape_count == 0 {
            return;
        }

        self.grid_geometry_uniforms = None;
        let (width, height) = self.texture_size;
        #[cfg(test)]
        let force_full = self.force_full_grid_redraw;
        #[cfg(not(test))]
        let force_full = false;
        let scissor = if force_full {
            Some((0, 0, width, height))
        } else {
            geometry_regions::bounding_scissor(
                &self.context_menu_shapes,
                0.0,
                self.params.blend,
                0.0,
                (width, height),
            )
        };
        let mut uniforms = uniforms_from_params(
            &self.params,
            self.debug,
            (width, height),
            0.0,
            self.context_menu_shape_count,
            0.0,
            0.0,
            self.backdrop_mapping,
        );
        if !self.debug.disable_blur {
            uniforms.blur_radius = self
                .context_menu_blur_radius
                .unwrap_or(self.params.blur_radius);
        }
        uniforms.backdrop_replacement = self.context_menu_backdrop_replacement;
        uniforms.glass_darkness = self.context_menu_glass_darkness;
        // Apply only this panel's manual darkness to the completed scene.
        uniforms.auto_darkness_enabled = 0;
        queue.write_buffer(
            &self.context_menu_uniform_buffer,
            0,
            bytemuck::bytes_of(&uniforms),
        );

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("liquid glass context menu geometry pass"),
                color_attachments: &[
                    Some(wgpu::RenderPassColorAttachment {
                        view: &self.overlay_geometry_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                    Some(wgpu::RenderPassColorAttachment {
                        view: &self.overlay_tint_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                ],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if let Some((x, y, w, h)) = scissor {
                pass.set_pipeline(&self.geometry_pipeline);
                pass.set_bind_group(0, &self.context_menu_geometry_bind_group, &[]);
                pass.set_scissor_rect(x, y, w, h);
                pass.draw(0..3, 0..1);
            }
        }

        if scissor.is_some() || self.debug.flags() != 0 {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("liquid glass context menu final pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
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
            pass.set_pipeline(&self.final_pipeline);
            pass.set_bind_group(0, &self.context_menu_final_bind_group, &[]);
            if !force_full && self.debug.flags() == 0 {
                if let Some((x, y, w, h)) = scissor {
                    pass.set_scissor_rect(x, y, w, h);
                }
            }
            pass.draw(0..3, 0..1);
        }
    }
}

/// GPU profiler scope names for the shared pyramid users. Global = backdrop
/// pyramid; completed = context-menu/settings completed-scene blur.
const GLOBAL_BLUR_DOWN_SCOPES: [&str; 3] = [
    "global_blur_down_1",
    "global_blur_down_2",
    "global_blur_down_3",
];
const GLOBAL_BLUR_UP_SCOPES: [&str; 3] =
    ["global_blur_up_1", "global_blur_up_2", "global_blur_up_3"];
const COMPLETED_BLUR_DOWN_SCOPES: [&str; 3] = [
    "completed_blur_down_1",
    "completed_blur_down_2",
    "completed_blur_down_3",
];
const COMPLETED_BLUR_UP_SCOPES: [&str; 3] = [
    "completed_blur_up_1",
    "completed_blur_up_2",
    "completed_blur_up_3",
];

/// Screen- and capture-space rectangles that limit the completed-scene
/// copy/flatten/blur chain to the pixels a lane's glass can actually sample.
#[derive(Clone, Copy, Debug)]
struct CompletedSceneRoi {
    /// Viewport-space (x, y, w, h) copied from the pre-scene surface.
    copy: (u32, u32, u32, u32),
    /// Capture-space (x, y, w, h) for the flatten output and blur pyramid.
    blur: (u32, u32, u32, u32),
}

/// Build one complete downsample + upsample chain into a full-resolution
/// output inside the caller's command encoder. The shared pyramid is only
/// scratch storage; callers must bind the returned `output` texture in the
/// final material pass, never an intermediate level from `levels`.
#[allow(clippy::too_many_arguments)]
fn encode_blur_profile(
    encoder: &mut wgpu::CommandEncoder,
    profiler: &GpuProfilerState,
    downsample_pipeline: &wgpu::RenderPipeline,
    upsample_pipeline: &wgpu::RenderPipeline,
    levels: &[(wgpu::Texture, wgpu::TextureView); 3],
    output: &wgpu::TextureView,
    down_bind_groups: &[wgpu::BindGroup; 3],
    up_bind_groups: &[wgpu::BindGroup; 3],
    level_count: usize,
    down_scopes: [&'static str; 3],
    up_scopes: [&'static str; 3],
) {
    debug_assert!((1..=3).contains(&level_count));

    for i in 0..level_count {
        let label = down_scopes[i];
        let profile_scope = profiler.begin_pass(label, encoder);
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some(label),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &levels[i].1,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: profile_scope.timestamp_writes(),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(downsample_pipeline);
            pass.set_bind_group(0, &down_bind_groups[i], &[]);
            pass.draw(0..3, 0..1);
        }
        profiler.end(encoder, profile_scope);
    }

    for j in 0..level_count {
        let destination = if j == level_count - 1 {
            output
        } else {
            &levels[level_count - 2 - j].1
        };
        let bind_index = 3 - level_count + j;
        let label = up_scopes[j];
        let profile_scope = profiler.begin_pass(label, encoder);
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some(label),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: destination,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: profile_scope.timestamp_writes(),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(upsample_pipeline);
            pass.set_bind_group(0, &up_bind_groups[bind_index], &[]);
            pass.draw(0..3, 0..1);
        }
        profiler.end(encoder, profile_scope);
    }
}

/// Union of a lane's shape bounds in screen space, clipped to the viewport.
/// Screen-fixed lanes (context menu, settings panel) pass a scroll of zero.
fn completed_scene_screen_bounds(
    shapes: &[GlassShape],
    width: u32,
    height: u32,
) -> Option<[f32; 4]> {
    let viewport = [0.0, 0.0, width.max(1) as f32, height.max(1) as f32];
    let mut union: Option<[f32; 4]> = None;
    for shape in shapes {
        if shape.is_clip_only() {
            continue;
        }
        let Some(bounds) = intersect_bounds(shape.screen_bounds(0.0), viewport) else {
            continue;
        };
        union = Some(match union {
            Some(current) => [
                current[0].min(bounds[0]),
                current[1].min(bounds[1]),
                current[2].max(bounds[2]),
                current[3].max(bounds[3]),
            ],
            None => bounds,
        });
    }
    union
}
