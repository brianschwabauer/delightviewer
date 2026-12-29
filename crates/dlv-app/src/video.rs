//! Turning a `dv-playback` frame into something the viewer can draw (§6 M2).
//!
//! **The integration choice.** dv-playback publishes each frame as two wgpu
//! textures (Y in R8, UV in Rg8) plus the metadata its NV12 shader needs.
//! delightvideo draws those straight to the screen through an `egui_wgpu`
//! paint callback, letting the callback rect do the letterboxing. The viewer
//! cannot: M1's whole view transform — fit, zoom about a point, pan with
//! rubber-band, the slide transition, the crossfade — is arithmetic on an
//! `egui::Mesh`'s quad, and a paint callback would have to re-implement all of
//! it inside the frame shader's uv affine, in a second coordinate system.
//!
//! So the frame shader runs **into an offscreen RGBA texture** at source
//! resolution instead, once per newly decoded frame, and that texture is
//! registered with egui (`Renderer::register_native_texture`). From there a
//! video frame is a `TextureId` of known pixel size — exactly what a decoded
//! still is — and `app.rs` draws it with the same `draw_item` as a JPEG. One
//! extra fullscreen pass per *decoded* frame (not per presented frame) buys
//! the entire M1 gesture layer for free.
//!
//! The shader is dv-playback's own `FRAME_WGSL` with dv-playback's own
//! `FrameUniforms` packing, so the viewer's color handling — limited range,
//! BT.601/709 — cannot drift from delightvideo's (§4.2).
//!
//! **M5: the grade rides along.** `FRAME_WGSL`'s grade block is right there in
//! the pass that is already running, so grading a video in edit mode costs one
//! `set_grade` call and nothing else — no second pipeline, no second texture,
//! no per-frame CPU work. The graded frame is what plays, at full rate, and it
//! is *literally* the same code `videoexport::render` walks the file with. A
//! still needs `edit/grade.rs`'s separate RGBA pipeline because it has no NV12
//! planes to feed this one; a video does not.

use egui_wgpu::wgpu;

use dlv_doc::grade::GradeParams;
use dv_playback::frame_shader::{FrameUniforms, FRAME_WGSL};
use dv_playback::VideoFrameTex;

/// The offscreen target, plus its registration with egui.
struct Target {
    /// Held only to keep the texture alive behind `view`, which is what egui
    /// samples.
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    id: egui::TextureId,
    width: u32,
    height: u32,
}

/// A converted frame: an egui texture and the source size it was decoded at.
#[derive(Clone, Copy)]
pub struct FrameTex {
    pub id: egui::TextureId,
    pub width: u32,
    pub height: u32,
}

pub struct FrameConverter {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    /// One 96-byte uniform buffer for the life of the converter — the packing
    /// is fixed size, so a grade or a new frame is a `write_buffer`, never an
    /// allocation.
    uniforms: wgpu::Buffer,
    /// The bind group and the frame it names. dv-playback uploads each decoded
    /// frame into *new* Y/UV textures, so the plane views really do change per
    /// frame and the group has to be rebuilt then — but a re-convert of the
    /// same frame (a grade change, §M5) reuses it, because the uniform buffer
    /// it points at is the one being rewritten.
    bind: Option<((i64, u64), wgpu::BindGroup)>,
    target: Option<Target>,
    /// pts + serial of the frame already in `target`, so a redraw that the
    /// decoder has not overtaken costs nothing.
    current: Option<(i64, u64)>,
    /// The grade the converted frame was rendered with. A grade change has to
    /// re-run the pass on a frame the decoder has *not* overtaken, which is
    /// the whole reason it is part of the cache key rather than beside it.
    current_grade: GradeParams,
}

/// egui samples user textures as sRGB-encoded ("gamma") values, and the frame
/// shader's last step is exactly that encode — so the target is `Unorm`, not
/// `UnormSrgb`, and no conversion happens twice.
const TARGET_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

impl FrameConverter {
    pub fn new(device: &wgpu::Device) -> FrameConverter {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("dlv-frame-nv12"),
            source: wgpu::ShaderSource::Wgsl(FRAME_WGSL.into()),
        });
        let tex_entry = |binding: u32| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("dlv-frame-bind"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                tex_entry(1),
                tex_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("dlv-frame-pipeline"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("dlv-frame-nv12"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: TARGET_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("dlv-frame-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("dlv-frame-uniforms"),
            // Asked of the packing itself, so the size cannot drift from it.
            size: FrameUniforms::new(
                false,
                1.0,
                dv_playback::ColorMatrix::Bt601,
                dv_playback::Transfer::Sdr,
            )
            .to_bytes()
            .len() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        FrameConverter {
            pipeline,
            layout,
            sampler,
            uniforms,
            bind: None,
            target: None,
            current: None,
            current_grade: GradeParams::default(),
        }
    }

    /// The frame already converted, if any.
    pub fn current(&self) -> Option<FrameTex> {
        let target = self.target.as_ref()?;
        self.current?;
        Some(FrameTex {
            id: target.id,
            width: target.width,
            height: target.height,
        })
    }

    /// Convert `frame` unless it is the one already converted — a redraw the
    /// decoder has not overtaken costs nothing.
    pub fn convert(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        renderer: &mut egui_wgpu::Renderer,
        frame: &VideoFrameTex,
        grade: &GradeParams,
    ) -> FrameTex {
        let key = (frame.pts_us, frame.source_serial);
        if self.current == Some(key) && self.current_grade == *grade {
            if let Some(t) = self.current() {
                return t;
            }
        }
        self.ensure_target(device, renderer, frame.width.max(1), frame.height.max(1));
        let Some(target) = &self.target else {
            // Cannot happen — `ensure_target` either sets it or the device is
            // gone — but the fallback must not be a panic in a viewer.
            return FrameTex {
                id: egui::TextureId::default(),
                width: 1,
                height: 1,
            };
        };

        // Identity placement: the target IS the source frame, at source size,
        // and the app's view transform does the framing. The grade is the one
        // thing that is *not* left to the view transform — it is a color
        // operation and belongs in the shader that is already decoding color.
        let mut uniforms =
            FrameUniforms::new(frame.limited_range, 1.0, frame.matrix, frame.transfer);
        uniforms.set_grade(grade);
        queue.write_buffer(&self.uniforms, 0, &uniforms.to_bytes());
        if self.bind.as_ref().is_none_or(|(k, _)| *k != key) {
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("dlv-frame-bind"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.uniforms.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&frame.y),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(&frame.uv),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                ],
            });
            self.bind = Some((key, bind_group));
        }
        let bind_group = &self.bind.as_ref().expect("just set").1;

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("dlv-frame-convert"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("dlv-frame-convert"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target.view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        queue.submit([encoder.finish()]);

        self.current = Some(key);
        self.current_grade = *grade;
        FrameTex {
            id: target.id,
            width: target.width,
            height: target.height,
        }
    }

    /// Drop the target and its egui registration — on quit, and whenever the
    /// viewer moves off a temporal file.
    pub fn clear(&mut self, renderer: &mut egui_wgpu::Renderer) {
        if let Some(t) = self.target.take() {
            renderer.free_texture(&t.id);
        }
        self.current = None;
        // Holding the group would hold the last frame's Y/UV textures with it.
        self.bind = None;
    }

    fn ensure_target(
        &mut self,
        device: &wgpu::Device,
        renderer: &mut egui_wgpu::Renderer,
        width: u32,
        height: u32,
    ) {
        if let Some(t) = &self.target {
            if t.width == width && t.height == height {
                return;
            }
        }
        self.clear(renderer);
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("dlv-frame-rgba"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TARGET_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let id = renderer.register_native_texture(device, &view, wgpu::FilterMode::Linear);
        self.target = Some(Target {
            _texture: texture,
            view,
            id,
            width,
            height,
        });
    }
}
