//! The export frame renderer: NV12 in, graded and cropped RGBA out.
//!
//! This is `video.rs`'s converter with two changes and no third: it renders at
//! the **output** size rather than the source size (the crop is the difference)
//! and it copies the result back to the CPU instead of registering it with
//! egui. Everything that decides what a pixel *is* — `FRAME_WGSL`,
//! `FrameUniforms`, the `Rgba8Unorm` target that stops the sRGB encode
//! happening twice — is the same code the preview runs.
//!
//! It runs on the app's own `Device`/`Queue`, cloned into the worker (both are
//! `Send + Sync`, which is how `dv_playback::Playback` takes them too). One
//! adapter, one shader compilation, one set of numbers: WYSIWYG is not an
//! argument about two implementations agreeing, because there is one.

use dlv_doc::grade::GradeParams;
use dv_media::Nv12Frame;
use dv_playback::frame_shader::{FrameUniforms, FRAME_WGSL};
use egui_wgpu::wgpu;

/// `copy_texture_to_buffer` wants rows aligned to 256 bytes.
const ALIGN: u32 = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;

pub struct FrameRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    target: wgpu::Texture,
    view: wgpu::TextureView,
    readback: wgpu::Buffer,
    width: u32,
    height: u32,
    padded_bpr: u32,
    /// Tightly packed RGBA, refilled per frame and handed out by reference.
    rgba: Vec<u8>,
}

impl FrameRenderer {
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        width: u32,
        height: u32,
    ) -> Result<FrameRenderer, String> {
        let width = width.max(2);
        let height = height.max(2);
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("dlv-export-frame"),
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
            label: Some("dlv-export-bind"),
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
            label: Some("dlv-export-pipeline"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("dlv-export-frame"),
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
                    // Non-sRGB: the shader encodes sRGB itself, exactly as the
                    // preview's target does.
                    format: wgpu::TextureFormat::Rgba8Unorm,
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
            label: Some("dlv-export-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("dlv-export-target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let padded_bpr = (width * 4).div_ceil(ALIGN) * ALIGN;
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("dlv-export-readback"),
            size: (padded_bpr * height) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        Ok(FrameRenderer {
            device: device.clone(),
            queue: queue.clone(),
            pipeline,
            layout,
            sampler,
            target,
            view,
            readback,
            width,
            height,
            padded_bpr,
            rgba: vec![0; (width * height * 4) as usize],
        })
    }

    /// One frame: upload the planes, draw through the shader with the grade
    /// and crop window in the uniforms, read the result back.
    pub fn render(
        &mut self,
        frame: &Nv12Frame,
        window: [f32; 4],
        grade: &GradeParams,
    ) -> Result<&[u8], String> {
        let bind = self.upload(frame, window, grade);
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("dlv-export-frame"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("dlv-export-frame"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.view,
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
            pass.set_bind_group(0, &bind, &[]);
            pass.draw(0..3, 0..1);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.padded_bpr),
                    rows_per_image: None,
                },
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit([encoder.finish()]);

        let (tx, rx) = std::sync::mpsc::channel();
        self.readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |r| {
                let _ = tx.send(r.is_ok());
            });
        let ok = loop {
            match rx.try_recv() {
                Ok(ok) => break ok,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.device
                        .poll(wgpu::PollType::wait_indefinitely())
                        .map_err(|e| format!("device poll: {e:?}"))?;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return Err("the readback callback was dropped".into())
                }
            }
        };
        if !ok {
            return Err("mapping the readback buffer failed".into());
        }
        {
            let view = self.readback.slice(..).get_mapped_range();
            let row = (self.width * 4) as usize;
            for (r, src) in view.chunks_exact(self.padded_bpr as usize).enumerate() {
                self.rgba[r * row..(r + 1) * row].copy_from_slice(&src[..row]);
            }
        }
        self.readback.unmap();
        Ok(&self.rgba)
    }

    fn upload(&self, f: &Nv12Frame, window: [f32; 4], grade: &GradeParams) -> wgpu::BindGroup {
        let make = |label: &str, w: u32, h: u32, format: wgpu::TextureFormat| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: w.max(1),
                    height: h.max(1),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let y_tex = make(
            "dlv-export-y",
            f.width,
            f.height,
            wgpu::TextureFormat::R8Unorm,
        );
        let uv_tex = make(
            "dlv-export-uv",
            f.width / 2,
            f.height / 2,
            wgpu::TextureFormat::Rg8Unorm,
        );
        // Both planes are `width` bytes per row: Y is R8 at full width, UV is
        // Rg8 (two bytes) at half width.
        for (tex, data, w, h) in [
            (&y_tex, &f.y, f.width, f.height),
            (&uv_tex, &f.uv, f.width / 2, f.height / 2),
        ] {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(f.width),
                    rows_per_image: None,
                },
                wgpu::Extent3d {
                    width: w.max(1),
                    height: h.max(1),
                    depth_or_array_layers: 1,
                },
            );
        }
        let mut uniforms = FrameUniforms::new(
            f.limited_range,
            1.0,
            matches!(f.matrix, dv_media::ColorMatrix::Bt709),
        );
        uniforms.set_window(window);
        uniforms.set_grade(grade);
        let bytes = uniforms.to_bytes();
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("dlv-export-uniforms"),
            size: bytes.len() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue.write_buffer(&buffer, 0, &bytes);
        let y_view = y_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let uv_view = uv_tex.create_view(&wgpu::TextureViewDescriptor::default());
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("dlv-export-bind"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&y_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&uv_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        })
    }
}
