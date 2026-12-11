use std::{
    fs,
    num::NonZeroU64,
    path::{Path, PathBuf},
};

const LAUNCHPAD_UNIFORMS_SIZE: u64 = 80;
const GLASS_UNIFORMS_SIZE: u64 = 160;
const BLUR_UNIFORMS_SIZE: u64 = 16;
const SCENE_FLATTEN_UNIFORMS_SIZE: u64 = 32;
const SURFACE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8UnormSrgb;
const GEOMETRY_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const TINT_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const BLUR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const AUTO_DARKNESS_UNIFORMS_SIZE: u64 = 16;
const AUTO_DARKNESS_STATE_SIZE: u64 = 96;

#[test]
fn toggle_lens_preserves_sharp_scene_colors_even_with_panel_effects_enabled() {
    use wgpu::util::DeviceExt;
    pollster::block_on(async {
        let (device, queue) = create_device().await;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("toggle lens color regression"),
            source: wgpu::ShaderSource::Wgsl(
                include_str!("../assets/shaders/liquid_glass_final.wgsl").into(),
            ),
        });
        for format in [
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        ] {
            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("toggle lens regression pipeline"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_toggle"),
                    compilation_options: Default::default(),
                    targets: &[Some(color_target(format, None))],
                }),
                primitive: triangle_list_no_cull(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            });
            let size = wgpu::Extent3d {
                width: 8,
                height: 1,
                depth_or_array_layers: 1,
            };
            let make_texture = |label, format, usage| {
                device.create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage,
                    view_formats: &[],
                })
            };
            let source = make_texture(
                "sharp green track",
                format,
                wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            );
            let geometry = make_texture(
                "flat lens interior",
                wgpu::TextureFormat::Rgba8Unorm,
                wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            );
            let desktop = make_texture(
                "wrong desktop source",
                format,
                wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            );
            let target = make_texture(
                "toggle output",
                format,
                wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            );
            // Alternating one-pixel stripes catch blur as well as whitening,
            // double sRGB encoding, and accidental desktop sampling.
            let colors: Vec<u8> = (0..8)
                .flat_map(|i| {
                    if i % 2 == 0 {
                        [42, 174, 73, 255]
                    } else {
                        [18, 38, 61, 255]
                    }
                })
                .collect();
            for (texture, bytes) in [
                (&source, colors.clone()),
                (&geometry, [128, 128, 255, 255].repeat(8)),
                (&desktop, [255, 0, 255, 255].repeat(8)),
            ] {
                queue.write_texture(
                    texture.as_image_copy(),
                    &bytes,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(32),
                        rows_per_image: Some(1),
                    },
                    size,
                );
            }
            // Follow the shared GlassUniforms size, including fields added by
            // the base branch. Set intentionally hostile shared
            // panel parameters: blur 30, saturation .1, manual darkness 1,
            // automatic darkness enabled, and a cropped desktop mapping.
            let mut uniforms = [0.0f32; GLASS_UNIFORMS_SIZE as usize / std::mem::size_of::<f32>()];
            uniforms[0] = 8.0;
            uniforms[1] = 1.0;
            uniforms[3] = 3.0;
            uniforms[6] = 30.0;
            uniforms[7] = 0.1;
            uniforms[17] = 30.0;
            uniforms[23] = f32::from_bits(1);
            uniforms[24] = -16.0;
            uniforms[26] = 32.0;
            uniforms[27] = 32.0;
            uniforms[28] = 1.0;
            let uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("toggle regression uniforms"),
                contents: bytemuck::cast_slice(&uniforms),
                usage: wgpu::BufferUsages::UNIFORM,
            });
            let source_view = source.create_view(&Default::default());
            let geometry_view = geometry.create_view(&Default::default());
            let desktop_view = desktop.create_view(&Default::default());
            let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            });
            let bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("toggle regression bindings"),
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: uniform_buffer.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&source_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::TextureView(&geometry_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: wgpu::BindingResource::TextureView(&desktop_view),
                    },
                ],
            });
            let readback = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("toggle regression readback"),
                size: 256,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let mut encoder = device.create_command_encoder(&Default::default());
            {
                let view = target.create_view(&Default::default());
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("toggle regression draw"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&pipeline);
                pass.set_bind_group(0, &bindings, &[]);
                pass.draw(0..3, 0..1);
            }
            encoder.copy_texture_to_buffer(
                target.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(256),
                        rows_per_image: Some(1),
                    },
                },
                size,
            );
            queue.submit([encoder.finish()]);
            readback
                .slice(..)
                .map_async(wgpu::MapMode::Read, |result| result.unwrap());
            device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: None,
                })
                .unwrap();
            let pixels = readback.slice(..).get_mapped_range();
            for (actual, expected) in pixels[..32].iter().zip(&colors) {
                assert!(
                    actual.abs_diff(*expected) <= 1,
                    "{format:?}: color changed: {actual} != {expected}"
                );
            }
            drop(pixels);
            readback.unmap();
        }
    });
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct TestAutoDarknessUniforms {
    now: f32,
    mode: u32,
    flags: u32,
    max_darkness: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, bytemuck::Pod, bytemuck::Zeroable)]
struct TestAutoDarknessState {
    from_darkness: f32,
    target_darkness: f32,
    transition_started_at: f32,
    filtered_coverage: f32,
    last_full_update_at: f32,
    initialized: u32,
    classification_count: u32,
    displayed_darkness: f32,
    probe_samples: [f32; 16],
}

#[test]
fn blur_downsample_preserves_constant_color_energy() {
    const NORMALIZATION: f32 = 1.0 / 8.0;
    let constant_output = (4.0 * 0.5 + 4.0 * 1.0 + 4.0 * 0.25 + 1.0) * NORMALIZATION;
    assert!((constant_output - 1.0).abs() < f32::EPSILON);

    let shader = include_str!("../assets/shaders/liquid_glass_blur_downsample.wgsl");
    assert!(shader.contains("const KERNEL_NORMALIZATION: f32 = 1.0 / 8.0;"));
    assert_eq!(shader.matches("KERNEL_NORMALIZATION").count(), 5);
}

/// Execute the production glass transform, not a duplicate shader. This
/// catches replacing edit geometry with reveal-only geometry, omitting scroll,
/// and measuring the gather direction before the page's scroll offset.
#[test]
fn folder_glass_composes_reveal_scroll_and_edit_motion_on_gpu() {
    use wgpu::util::DeviceExt;
    pollster::block_on(async {
        let (device, queue) = create_device().await;
        let source = [
            include_str!("../src/shader_presentation.wgsl"),
            include_str!("../assets/shaders/liquid_glass_geometry.wgsl"),
            r#"
@group(0) @binding(2) var<storage, read_write> result: array<vec4<f32>>;
@compute @workgroup_size(1)
fn check_transform(@builtin(global_invocation_id) id: vec3<u32>) {
    let shape = shapes[id.x];
    result[id.x] = vec4<f32>(resolved_center(shape), shape_launch_scale(shape), shape_launch_progress(shape));
}
"#,
        ].concat();
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("production folder transform test"),
            source: wgpu::ShaderSource::Wgsl(source.into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("folder transform test"),
            layout: None,
            module: &shader,
            entry_point: Some("check_transform"),
            compilation_options: Default::default(),
            cache: None,
        });
        // Existing scrolling, edit-wiggling, fixed frame, clip-only, dragged
        // control: presentation must compose with, not replace, these kinds.
        let kinds = [0u32, 5, 1, 3, 6];
        let mut shape_data = Vec::new();
        for kind in kinds {
            let mut shape = [0.0f32; 24];
            shape[0..4].copy_from_slice(&[1100.0, 260.0, 84.0, 84.0]);
            shape[4] = 19.0;
            shape[5] = f32::from_bits(kind);
            shape[16..20].copy_from_slice(&[1100.0, 260.0, 0.37, 1.0]);
            shape_data.extend_from_slice(&shape);
        }
        let shapes = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: None,
            contents: bytemuck::cast_slice(&shape_data),
            usage: wgpu::BufferUsages::STORAGE,
        });
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: GLASS_UNIFORMS_SIZE,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let size = (kinds.len() * 16) as u64;
        let output = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniforms.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: shapes.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: output.as_entire_binding(),
                },
            ],
        });
        for enabled in [false, true] {
            for scroll in [0.0f32, -800.0] {
                for progress in [0.0f32, 0.45, 1.0] {
                    let mut values = [0.0f32; 40];
                    values[2] = scroll;
                    values[20] = 0.5;
                    values[30] = 0.14;
                    values[31] = f32::from_bits(u32::from(enabled));
                    values[32..36].copy_from_slice(&[progress, 1.0, 0.84, 0.14]);
                    values[36..40].copy_from_slice(&[640.0, 400.0, 480.0, 300.0]);
                    queue.write_buffer(&uniforms, 0, bytemuck::cast_slice(&values));
                    let mut encoder = device.create_command_encoder(&Default::default());
                    {
                        let mut pass = encoder.begin_compute_pass(&Default::default());
                        pass.set_pipeline(&pipeline);
                        pass.set_bind_group(0, &group, &[]);
                        pass.dispatch_workgroups(kinds.len() as u32, 1, 1);
                    }
                    encoder.copy_buffer_to_buffer(&output, 0, &readback, 0, size);
                    queue.submit([encoder.finish()]);
                    readback
                        .slice(..)
                        .map_async(wgpu::MapMode::Read, |r| r.unwrap());
                    device
                        .poll(wgpu::PollType::Wait {
                            submission_index: None,
                            timeout: None,
                        })
                        .unwrap();
                    let mapped = readback.slice(..).get_mapped_range();
                    let actual: &[[f32; 4]] = bytemuck::cast_slice(&mapped);
                    for (index, kind) in kinds.iter().copied().enumerate() {
                        let scrolling = kind == 0 || kind == 5;
                        let pivot = [1100.0 + if scrolling { scroll } else { 0.0 }, 260.0];
                        let norm = [(pivot[0] - 640.0) / 480.0, (pivot[1] - 400.0) / 300.0];
                        let radius = norm[0].hypot(norm[1]);
                        let delay = radius.min(1.0) * 0.14;
                        let local = ((progress - delay) / (1.0 - delay)).clamp(0.0, 1.0);
                        let p = if enabled && scrolling {
                            local * local * (3.0 - 2.0 * local)
                        } else {
                            1.0
                        };
                        let scale = 0.84 + 0.16 * p;
                        let travel = 42.0 * (1.0 - p);
                        let bob = if kind == 5 || kind == 6 {
                            ((0.5f32 + 0.37) * 8.0).sin().abs() * 2.0
                        } else {
                            0.0
                        };
                        let expected = [
                            pivot[0] + norm[0] / radius * travel,
                            pivot[1] - bob * scale + norm[1] / radius * travel,
                            scale,
                            p,
                        ];
                        for lane in 0..4 {
                            assert!((actual[index][lane] - expected[lane]).abs() < 0.002,
                                "kind={kind} enabled={enabled} scroll={scroll} progress={progress}: {:?} != {expected:?}", actual[index]);
                        }
                    }
                    drop(mapped);
                    readback.unmap();
                }
            }
        }
    });
}

#[test]
fn auto_darkness_uses_parallel_reduction_and_per_frame_interpolation() {
    let reduction = include_str!("../assets/shaders/liquid_glass_backdrop_stats.wgsl");
    assert!(reduction.contains("@compute @workgroup_size(16, 16, 1)"));
    assert!(reduction.contains("elapsed >= 0.125"));
    assert!(reduction.contains("probe_delta >= 0.035"));

    assert!(reduction.contains("state.displayed_darkness = interpolated_darkness(u.now);"));

    let final_shader = include_str!("../assets/shaders/liquid_glass_final.wgsl");
    assert!(final_shader.contains("return auto_darkness.displayed_darkness;"));
}

#[test]
fn auto_darkness_compute_respects_maximum_and_update_modes() {
    pollster::block_on(async {
        let (device, queue) = create_device().await;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("auto darkness execution test shader"),
            source: wgpu::ShaderSource::Wgsl(
                include_str!("../assets/shaders/liquid_glass_backdrop_stats.wgsl").into(),
            ),
        });
        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("auto darkness execution test bgl"),
            entries: &[
                texture_entry_for(0, true, wgpu::ShaderStages::COMPUTE),
                sampler_entry_for(1, wgpu::ShaderStages::COMPUTE),
                uniform_entry(2, wgpu::ShaderStages::COMPUTE, AUTO_DARKNESS_UNIFORMS_SIZE),
                storage_entry(
                    3,
                    wgpu::ShaderStages::COMPUTE,
                    false,
                    AUTO_DARKNESS_STATE_SIZE,
                ),
            ],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("auto darkness execution test pipeline layout"),
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("auto darkness execution test pipeline"),
            layout: Some(&layout),
            module: &shader,
            entry_point: Some("cs_main"),
            compilation_options: Default::default(),
            cache: None,
        });

        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("auto darkness execution test backdrop"),
            size: wgpu::Extent3d {
                width: 16,
                height: 16,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        write_test_backdrop(&queue, &texture, 255);
        let texture_view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor::default());
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("auto darkness execution test uniforms"),
            size: AUTO_DARKNESS_UNIFORMS_SIZE,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let state = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("auto darkness execution test state"),
            size: AUTO_DARKNESS_STATE_SIZE,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("auto darkness execution test bind group"),
            layout: &bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&texture_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: uniforms.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: state.as_entire_binding(),
                },
            ],
        });

        reset_test_auto_darkness_state(&queue, &state);
        dispatch_test_auto_darkness(
            &device,
            &queue,
            &pipeline,
            &bind_group,
            &uniforms,
            TestAutoDarknessUniforms {
                now: 0.0,
                mode: 1,
                flags: 1,
                max_darkness: 0.42,
            },
        );
        let initial = read_test_auto_darkness_state(&device, &queue, &state);
        assert_eq!(initial.classification_count, 1);
        assert!((initial.target_darkness - 0.42).abs() < 0.0001);

        // Adaptive mode skips a stable frame before the 125 ms deadline, but
        // performs a full classification at the deadline.
        for now in [0.05, 0.126] {
            dispatch_test_auto_darkness(
                &device,
                &queue,
                &pipeline,
                &bind_group,
                &uniforms,
                TestAutoDarknessUniforms {
                    now,
                    mode: 1,
                    flags: 0,
                    max_darkness: 0.42,
                },
            );
        }
        let adaptive = read_test_auto_darkness_state(&device, &queue, &state);
        assert_eq!(adaptive.classification_count, 2);

        // A coarse-probe change wakes adaptive mode immediately, before the
        // next 8 Hz deadline.
        write_test_backdrop(&queue, &texture, 0);
        dispatch_test_auto_darkness(
            &device,
            &queue,
            &pipeline,
            &bind_group,
            &uniforms,
            TestAutoDarknessUniforms {
                now: 0.14,
                mode: 1,
                flags: 0,
                max_darkness: 0.42,
            },
        );
        let changed = read_test_auto_darkness_state(&device, &queue, &state);
        assert_eq!(changed.classification_count, 3);

        // Fixed mode ignores probe changes and runs only on its 8 Hz cadence.
        reset_test_auto_darkness_state(&queue, &state);
        write_test_backdrop(&queue, &texture, 255);
        for (index, now) in [0.0, 0.05, 0.126].into_iter().enumerate() {
            dispatch_test_auto_darkness(
                &device,
                &queue,
                &pipeline,
                &bind_group,
                &uniforms,
                TestAutoDarknessUniforms {
                    now,
                    mode: 2,
                    flags: u32::from(index == 0),
                    max_darkness: 0.42,
                },
            );
        }
        let fixed = read_test_auto_darkness_state(&device, &queue, &state);
        assert_eq!(fixed.classification_count, 2);

        // Full-rate mode classifies every dispatched capture.
        reset_test_auto_darkness_state(&queue, &state);
        write_test_backdrop(&queue, &texture, 255);
        for (index, now) in [0.0, 0.01, 0.02].into_iter().enumerate() {
            dispatch_test_auto_darkness(
                &device,
                &queue,
                &pipeline,
                &bind_group,
                &uniforms,
                TestAutoDarknessUniforms {
                    now,
                    mode: 0,
                    flags: u32::from(index == 0),
                    max_darkness: 0.42,
                },
            );
        }
        let full_rate = read_test_auto_darkness_state(&device, &queue, &state);
        assert_eq!(full_rate.classification_count, 3);
    });
}

fn dispatch_test_auto_darkness(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    pipeline: &wgpu::ComputePipeline,
    bind_group: &wgpu::BindGroup,
    uniform_buffer: &wgpu::Buffer,
    uniforms: TestAutoDarknessUniforms,
) {
    queue.write_buffer(uniform_buffer, 0, bytemuck::bytes_of(&uniforms));
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("auto darkness execution test encoder"),
    });
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("auto darkness execution test pass"),
            timestamp_writes: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, bind_group, &[]);
        pass.dispatch_workgroups(1, 1, 1);
    }
    queue.submit(std::iter::once(encoder.finish()));
}

fn reset_test_auto_darkness_state(queue: &wgpu::Queue, state: &wgpu::Buffer) {
    queue.write_buffer(
        state,
        0,
        bytemuck::bytes_of(&TestAutoDarknessState::default()),
    );
}

fn read_test_auto_darkness_state(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    state: &wgpu::Buffer,
) -> TestAutoDarknessState {
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("auto darkness execution test readback"),
        size: AUTO_DARKNESS_STATE_SIZE,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("auto darkness execution test readback encoder"),
    });
    encoder.copy_buffer_to_buffer(state, 0, &readback, 0, AUTO_DARKNESS_STATE_SIZE);
    queue.submit(std::iter::once(encoder.finish()));
    let slice = readback.slice(..);
    slice.map_async(wgpu::MapMode::Read, |_| {});
    device
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        })
        .expect("poll auto darkness execution test readback");
    let mapped = slice.get_mapped_range();
    let result = bytemuck::pod_read_unaligned(&mapped);
    drop(mapped);
    readback.unmap();
    result
}

fn write_test_backdrop(queue: &wgpu::Queue, texture: &wgpu::Texture, value: u8) {
    let pixels = vec![value; 16 * 16 * 4];
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &pixels,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(16 * 4),
            rows_per_image: Some(16),
        },
        wgpu::Extent3d {
            width: 16,
            height: 16,
            depth_or_array_layers: 1,
        },
    );
}

const TILE_ATTRIBS: [wgpu::VertexAttribute; 5] = wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Float32x3, 3 => Float32, 4 => Float32x4];
const TILE_LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
    array_stride: 48,
    step_mode: wgpu::VertexStepMode::Instance,
    attributes: &TILE_ATTRIBS,
};

const GLYPH_ATTRIBS: [wgpu::VertexAttribute; 6] = wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4, 2 => Float32x4, 3 => Float32x4, 4 => Float32x4, 5 => Float32x4];
const GLYPH_LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
    array_stride: 96,
    step_mode: wgpu::VertexStepMode::Instance,
    attributes: &GLYPH_ATTRIBS,
};

const ICON_ATTRIBS: [wgpu::VertexAttribute; 4] = wgpu::vertex_attr_array![
    0 => Float32x4,
    1 => Float32x4,
    2 => Float32x4,
    3 => Float32x4
];
const ICON_LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
    array_stride: 64,
    step_mode: wgpu::VertexStepMode::Instance,
    attributes: &ICON_ATTRIBS,
};

#[test]
fn all_wgsl_shaders_compile_with_wgpu_validation() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut shader_paths = Vec::new();
    collect_wgsl_files(&manifest_dir.join("src"), &mut shader_paths);
    collect_wgsl_files(&manifest_dir.join("assets"), &mut shader_paths);
    shader_paths.sort();

    assert!(
        !shader_paths.is_empty(),
        "expected at least one .wgsl shader under src/ or assets/"
    );

    pollster::block_on(async {
        let (device, _queue) = create_device().await;

        for path in shader_paths {
            let label = shader_label(&manifest_dir, &path);
            let _shader = create_shader_module_checked(&device, &label, &path).await;
        }
    });
}

#[test]
fn liquid_glass_geometry_outputs_match_mrt_targets() {
    use wgpu::naga::{Binding, Scalar, ScalarKind, ShaderStage, TypeInner, VectorSize};

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let targets = geometry_color_targets();
    let expected = [
        ("geometry", wgpu::TextureFormat::Rgba16Float),
        ("tint", wgpu::TextureFormat::Rgba8Unorm),
    ];

    for path in [
        "assets/shaders/liquid_glass_geometry.wgsl",
        "assets/shaders/liquid_glass_badge_geometry.wgsl",
    ] {
        let source = read_shader_source(&manifest_dir.join(path));
        let module = wgpu::naga::front::wgsl::parse_str(&source)
            .unwrap_or_else(|err| panic!("{path}: {}", err.emit_to_string(&source)));
        let fragment = module
            .entry_points
            .iter()
            .find(|entry| entry.stage == ShaderStage::Fragment && entry.name == "fs_main")
            .unwrap_or_else(|| panic!("{path}: missing fs_main fragment entry point"));
        let result = fragment.function.result.as_ref().expect("fragment outputs");
        let TypeInner::Struct { members, .. } = &module.types[result.ty].inner else {
            panic!("{path}: expected geometry and tint fragment outputs");
        };
        assert_eq!(members.len(), targets.len(), "{path}: MRT output count");

        for (location, (name, format)) in expected.into_iter().enumerate() {
            let member = members
                .iter()
                .find(|member| member.name.as_deref() == Some(name))
                .unwrap_or_else(|| panic!("{path}: missing {name} output"));
            assert!(
                matches!(member.binding, Some(Binding::Location { location: actual, .. })
                    if actual == location as u32),
                "{path}: {name} must write to location {location}"
            );
            assert_eq!(
                module.types[member.ty].inner,
                TypeInner::Vector {
                    size: VectorSize::Quad,
                    scalar: Scalar {
                        kind: ScalarKind::Float,
                        width: 4,
                    },
                },
                "{path}: {name} must write vec4<f32>"
            );
            let target = targets[location].as_ref().expect("MRT color target");
            assert_eq!(target.format, format, "{path}: {name} target format");
            assert_eq!(target.blend, None, "{path}: {name} must replace its target");
            assert_eq!(target.write_mask, wgpu::ColorWrites::ALL);
        }
    }
}

#[test]
fn renderer_render_pipelines_compile_with_wgpu_validation() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    pollster::block_on(async {
        let (device, _queue) = create_device().await;

        create_launchpad_render_pipelines(&device, &manifest_dir).await;
        create_liquid_glass_render_pipelines(&device, &manifest_dir).await;
    });
}

async fn create_device() -> (wgpu::Device, wgpu::Queue) {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::all(),
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });

    let adapter = request_adapter(&instance).await;
    adapter
        .request_device(&wgpu::DeviceDescriptor {
            label: Some("wgsl validation device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            ..Default::default()
        })
        .await
        .expect("failed to create wgpu device for WGSL validation")
}

async fn request_adapter(instance: &wgpu::Instance) -> wgpu::Adapter {
    if let Ok(adapter) = instance.request_adapter(&adapter_options(false)).await {
        return adapter;
    }

    instance
        .request_adapter(&adapter_options(true))
        .await
        .expect("failed to request a wgpu adapter for WGSL validation")
}

fn adapter_options(force_fallback_adapter: bool) -> wgpu::RequestAdapterOptions<'static, 'static> {
    wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        compatible_surface: None,
        force_fallback_adapter,
    }
}

async fn create_launchpad_render_pipelines(device: &wgpu::Device, manifest_dir: &Path) {
    let uniform_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("test uniform bgl"),
        entries: &[uniform_entry(
            0,
            wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
            LAUNCHPAD_UNIFORMS_SIZE,
        )],
    });
    let texture_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("test texture bgl"),
        entries: &[
            uniform_entry(
                0,
                wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                LAUNCHPAD_UNIFORMS_SIZE,
            ),
            texture_entry(1, true),
            sampler_entry(2),
        ],
    });

    let tile_shader = create_shader_module_checked(
        device,
        "src/shader.wgsl",
        &manifest_dir.join("src/shader.wgsl"),
    )
    .await;
    let text_shader = create_shader_module_checked(
        device,
        "src/shader_text.wgsl",
        &manifest_dir.join("src/shader_text.wgsl"),
    )
    .await;
    let icon_shader = create_shader_module_checked(
        device,
        "src/shader_icon.wgsl",
        &manifest_dir.join("src/shader_icon.wgsl"),
    )
    .await;

    let tile_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("test tile pipeline layout"),
        bind_group_layouts: &[Some(&uniform_bgl)],
        immediate_size: 0,
    });
    let _tile_pipeline = create_render_pipeline_checked(
        device,
        "tile pipeline",
        &wgpu::RenderPipelineDescriptor {
            label: Some("test tile pipeline"),
            layout: Some(&tile_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &tile_shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[TILE_LAYOUT],
            },
            fragment: Some(wgpu::FragmentState {
                module: &tile_shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(color_target(
                    SURFACE_FORMAT,
                    Some(wgpu::BlendState::ALPHA_BLENDING),
                ))],
            }),
            primitive: triangle_list_no_cull(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        },
    )
    .await;

    let text_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("test text pipeline layout"),
        bind_group_layouts: &[Some(&texture_bgl)],
        immediate_size: 0,
    });
    let _text_pipeline = create_render_pipeline_checked(
        device,
        "text pipeline",
        &wgpu::RenderPipelineDescriptor {
            label: Some("test text pipeline"),
            layout: Some(&text_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &text_shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[GLYPH_LAYOUT],
            },
            fragment: Some(wgpu::FragmentState {
                module: &text_shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(color_target(
                    SURFACE_FORMAT,
                    Some(wgpu::BlendState::ALPHA_BLENDING),
                ))],
            }),
            primitive: triangle_list_no_cull(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        },
    )
    .await;

    let icon_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("test icon pipeline layout"),
        bind_group_layouts: &[Some(&texture_bgl)],
        immediate_size: 0,
    });
    let _icon_pipeline = create_render_pipeline_checked(
        device,
        "icon pipeline",
        &wgpu::RenderPipelineDescriptor {
            label: Some("test icon pipeline"),
            layout: Some(&icon_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &icon_shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[ICON_LAYOUT],
            },
            fragment: Some(wgpu::FragmentState {
                module: &icon_shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(color_target(
                    SURFACE_FORMAT,
                    Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                ))],
            }),
            primitive: triangle_list_no_cull(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        },
    )
    .await;
}

async fn create_liquid_glass_render_pipelines(device: &wgpu::Device, manifest_dir: &Path) {
    let geometry_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("test liquid glass geometry bgl"),
        entries: &[
            uniform_entry(0, wgpu::ShaderStages::VERTEX_FRAGMENT, GLASS_UNIFORMS_SIZE),
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
        ],
    });
    let blur_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("test liquid glass blur bgl"),
        entries: &[
            texture_entry(0, true),
            sampler_entry(1),
            uniform_entry(2, wgpu::ShaderStages::FRAGMENT, BLUR_UNIFORMS_SIZE),
        ],
    });
    let final_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("test liquid glass final bgl"),
        entries: &[
            uniform_entry(0, wgpu::ShaderStages::FRAGMENT, GLASS_UNIFORMS_SIZE),
            texture_entry(1, true),
            sampler_entry(2),
            texture_entry(3, false),
            texture_entry(4, true),
            texture_entry(5, true),
            storage_entry(
                6,
                wgpu::ShaderStages::FRAGMENT,
                true,
                AUTO_DARKNESS_STATE_SIZE,
            ),
            uniform_entry(7, wgpu::ShaderStages::FRAGMENT, AUTO_DARKNESS_UNIFORMS_SIZE),
        ],
    });
    let backdrop_stats_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("test liquid glass backdrop stats bgl"),
        entries: &[
            texture_entry_for(0, true, wgpu::ShaderStages::COMPUTE),
            sampler_entry_for(1, wgpu::ShaderStages::COMPUTE),
            uniform_entry(2, wgpu::ShaderStages::COMPUTE, AUTO_DARKNESS_UNIFORMS_SIZE),
            storage_entry(
                3,
                wgpu::ShaderStages::COMPUTE,
                false,
                AUTO_DARKNESS_STATE_SIZE,
            ),
        ],
    });
    let scene_flatten_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("test liquid glass scene flatten bgl"),
        entries: &[
            texture_entry(0, true),
            texture_entry(1, true),
            sampler_entry(2),
            uniform_entry(3, wgpu::ShaderStages::FRAGMENT, SCENE_FLATTEN_UNIFORMS_SIZE),
        ],
    });

    let geometry_shader = create_shader_module_checked(
        device,
        "assets/shaders/liquid_glass_geometry.wgsl",
        &manifest_dir.join("assets/shaders/liquid_glass_geometry.wgsl"),
    )
    .await;
    let badge_geometry_shader = create_shader_module_checked(
        device,
        "assets/shaders/liquid_glass_badge_geometry.wgsl",
        &manifest_dir.join("assets/shaders/liquid_glass_badge_geometry.wgsl"),
    )
    .await;
    let final_shader = create_shader_module_checked(
        device,
        "assets/shaders/liquid_glass_final.wgsl",
        &manifest_dir.join("assets/shaders/liquid_glass_final.wgsl"),
    )
    .await;
    let blur_downsample_shader = create_shader_module_checked(
        device,
        "assets/shaders/liquid_glass_blur_downsample.wgsl",
        &manifest_dir.join("assets/shaders/liquid_glass_blur_downsample.wgsl"),
    )
    .await;
    let blur_upsample_shader = create_shader_module_checked(
        device,
        "assets/shaders/liquid_glass_blur_upsample.wgsl",
        &manifest_dir.join("assets/shaders/liquid_glass_blur_upsample.wgsl"),
    )
    .await;
    let scene_flatten_shader = create_shader_module_checked(
        device,
        "assets/shaders/liquid_glass_scene_flatten.wgsl",
        &manifest_dir.join("assets/shaders/liquid_glass_scene_flatten.wgsl"),
    )
    .await;
    let backdrop_stats_shader = create_shader_module_checked(
        device,
        "assets/shaders/liquid_glass_backdrop_stats.wgsl",
        &manifest_dir.join("assets/shaders/liquid_glass_backdrop_stats.wgsl"),
    )
    .await;

    let geometry_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("test liquid glass geometry pipeline layout"),
        bind_group_layouts: &[Some(&geometry_bgl)],
        immediate_size: 0,
    });
    let _geometry_pipeline = create_fullscreen_render_pipeline_checked(
        device,
        "liquid glass geometry pipeline",
        "test liquid glass geometry pipeline",
        &geometry_pipeline_layout,
        &geometry_shader,
        &geometry_color_targets(),
    )
    .await;
    let _badge_geometry_pipeline = create_fullscreen_render_pipeline_checked(
        device,
        "liquid glass sparse badge geometry pipeline",
        "test liquid glass sparse badge geometry pipeline",
        &geometry_pipeline_layout,
        &badge_geometry_shader,
        &geometry_color_targets(),
    )
    .await;

    let blur_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("test liquid glass blur pipeline layout"),
        bind_group_layouts: &[Some(&blur_bgl)],
        immediate_size: 0,
    });
    let _blur_downsample_pipeline = create_fullscreen_render_pipeline_checked(
        device,
        "liquid glass blur downsample pipeline",
        "test liquid glass blur downsample pipeline",
        &blur_pipeline_layout,
        &blur_downsample_shader,
        &[Some(color_target(BLUR_FORMAT, None))],
    )
    .await;
    let _blur_upsample_pipeline = create_fullscreen_render_pipeline_checked(
        device,
        "liquid glass blur upsample pipeline",
        "test liquid glass blur upsample pipeline",
        &blur_pipeline_layout,
        &blur_upsample_shader,
        &[Some(color_target(BLUR_FORMAT, None))],
    )
    .await;

    let scene_flatten_pipeline_layout =
        device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("test liquid glass scene flatten pipeline layout"),
            bind_group_layouts: &[Some(&scene_flatten_bgl)],
            immediate_size: 0,
        });
    let _scene_flatten_pipeline = create_fullscreen_render_pipeline_checked(
        device,
        "liquid glass scene flatten pipeline",
        "test liquid glass scene flatten pipeline",
        &scene_flatten_pipeline_layout,
        &scene_flatten_shader,
        &[Some(color_target(BLUR_FORMAT, None))],
    )
    .await;

    let backdrop_stats_pipeline_layout =
        device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("test liquid glass backdrop stats pipeline layout"),
            bind_group_layouts: &[Some(&backdrop_stats_bgl)],
            immediate_size: 0,
        });
    let error_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let _backdrop_stats_pipeline =
        device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("test liquid glass backdrop stats pipeline"),
            layout: Some(&backdrop_stats_pipeline_layout),
            module: &backdrop_stats_shader,
            entry_point: Some("cs_main"),
            compilation_options: Default::default(),
            cache: None,
        });
    assert_no_validation_error(error_scope, "liquid glass backdrop stats pipeline").await;

    let final_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("test liquid glass final pipeline layout"),
        bind_group_layouts: &[Some(&final_bgl)],
        immediate_size: 0,
    });
    let _final_pipeline = create_fullscreen_render_pipeline_checked(
        device,
        "liquid glass final pipeline",
        "test liquid glass final pipeline",
        &final_pipeline_layout,
        &final_shader,
        &[Some(color_target(
            SURFACE_FORMAT,
            Some(premultiplied_blend()),
        ))],
    )
    .await;
}

fn read_shader_source(path: &Path) -> String {
    let source = fs::read_to_string(path).unwrap_or_else(|err| {
        panic!("failed to read WGSL shader {}: {err}", path.display());
    });

    if source.contains("launch_item_progress(") && !source.contains("fn launch_item_progress(") {
        [
            include_str!("../src/shader_presentation.wgsl"),
            source.as_str(),
        ]
        .concat()
    } else {
        source
    }
}

async fn create_shader_module_checked(
    device: &wgpu::Device,
    label: &str,
    path: &Path,
) -> wgpu::ShaderModule {
    let source = read_shader_source(path);
    let error_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    assert_no_validation_error(error_scope, label).await;
    shader
}

async fn create_render_pipeline_checked(
    device: &wgpu::Device,
    label: &str,
    descriptor: &wgpu::RenderPipelineDescriptor<'_>,
) -> wgpu::RenderPipeline {
    let error_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let pipeline = device.create_render_pipeline(descriptor);
    assert_no_validation_error(error_scope, label).await;
    pipeline
}

async fn assert_no_validation_error(error_scope: wgpu::ErrorScopeGuard, label: &str) {
    if let Some(error) = error_scope.pop().await {
        panic!("{label} failed wgpu validation: {error}");
    }
}

async fn create_fullscreen_render_pipeline_checked(
    device: &wgpu::Device,
    error_label: &str,
    pipeline_label: &str,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    targets: &[Option<wgpu::ColorTargetState>],
) -> wgpu::RenderPipeline {
    create_render_pipeline_checked(
        device,
        error_label,
        &wgpu::RenderPipelineDescriptor {
            label: Some(pipeline_label),
            layout: Some(layout),
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets,
            }),
            primitive: triangle_list_no_cull(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        },
    )
    .await
}

fn geometry_color_targets() -> [Option<wgpu::ColorTargetState>; 2] {
    // Keep the attachment order in sync with both geometry shaders and the
    // production pipelines: location 0 = geometry, location 1 = tint.
    [
        Some(color_target(GEOMETRY_FORMAT, None)),
        Some(color_target(TINT_FORMAT, None)),
    ]
}

fn uniform_entry(
    binding: u32,
    visibility: wgpu::ShaderStages,
    min_binding_size: u64,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: NonZeroU64::new(min_binding_size),
        },
        count: None,
    }
}

fn texture_entry(binding: u32, filterable: bool) -> wgpu::BindGroupLayoutEntry {
    texture_entry_for(binding, filterable, wgpu::ShaderStages::FRAGMENT)
}

fn texture_entry_for(
    binding: u32,
    filterable: bool,
    visibility: wgpu::ShaderStages,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn sampler_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    sampler_entry_for(binding, wgpu::ShaderStages::FRAGMENT)
}

fn sampler_entry_for(binding: u32, visibility: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    }
}

fn storage_entry(
    binding: u32,
    visibility: wgpu::ShaderStages,
    read_only: bool,
    min_binding_size: u64,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: NonZeroU64::new(min_binding_size),
        },
        count: None,
    }
}

fn color_target(
    format: wgpu::TextureFormat,
    blend: Option<wgpu::BlendState>,
) -> wgpu::ColorTargetState {
    wgpu::ColorTargetState {
        format,
        blend,
        write_mask: wgpu::ColorWrites::ALL,
    }
}

fn triangle_list_no_cull() -> wgpu::PrimitiveState {
    wgpu::PrimitiveState {
        topology: wgpu::PrimitiveTopology::TriangleList,
        cull_mode: None,
        ..Default::default()
    }
}

fn premultiplied_blend() -> wgpu::BlendState {
    wgpu::BlendState {
        color: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        },
        alpha: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        },
    }
}

fn collect_wgsl_files(dir: &Path, output: &mut Vec<PathBuf>) {
    if !dir.exists() {
        return;
    }

    for entry in fs::read_dir(dir).expect("failed to read shader directory") {
        let path = entry.expect("failed to read shader directory entry").path();

        if path.is_dir() {
            collect_wgsl_files(&path, output);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("wgsl") {
            output.push(path);
        }
    }
}

fn shader_label(manifest_dir: &Path, path: &Path) -> String {
    path.strip_prefix(manifest_dir)
        .unwrap_or(path)
        .display()
        .to_string()
}
