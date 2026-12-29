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
        Self::with_shader(device, queue, width, height, FRAME_WGSL)
    }

    /// [`Self::new`] with the frame shader's source given, so a test can run
    /// an older copy of it through the same pipeline.
    fn with_shader(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        width: u32,
        height: u32,
        wgsl: &str,
    ) -> Result<FrameRenderer, String> {
        let width = width.max(2);
        let height = height.max(2);
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("dlv-export-frame"),
            source: wgpu::ShaderSource::Wgsl(wgsl.into()),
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
        let mut uniforms = FrameUniforms::new(f.limited_range, 1.0, f.matrix, f.transfer);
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

#[cfg(test)]
mod tests {
    //! The HDR path checked three ways: a CPU mirror of the shader's math on
    //! known values, the real shader against the mirror on synthetic frames,
    //! and the whole decode against ffmpeg's own conversion of a patch clip.
    //! SDR frames are checked byte for byte against the shader as it was
    //! before HDR. The GPU and ffmpeg tests skip where either is missing.

    use std::path::Path;
    use std::process::{Command, Stdio};

    use dv_media::{ColorMatrix, Transfer};

    use super::*;

    // ── The CPU mirror ─────────────────────────────────────────────────────

    const M1: f64 = 0.1593017578125;
    const M2: f64 = 78.84375;
    const C1: f64 = 0.8359375;
    const C2: f64 = 18.8515625;
    const C3: f64 = 18.6875;
    const HLG_A: f64 = 0.17883277;
    const HLG_B: f64 = 0.28466892;
    const HLG_C: f64 = 0.55991073;
    const BT2020_TO_BT709: [[f64; 3]; 3] = [
        [1.660491, -0.587641, -0.072850],
        [-0.124550, 1.132900, -0.008349],
        [-0.018151, -0.100579, 1.118730],
    ];

    fn pq_to_nits(e: f64) -> f64 {
        let p = e.max(0.0).powf(1.0 / M2);
        10000.0 * ((p - C1).max(0.0) / (C2 - C3 * p)).powf(1.0 / M1)
    }

    fn nits_to_pq(l: f64) -> f64 {
        let y = (l.max(0.0) / 10000.0).powf(M1);
        ((C1 + C2 * y) / (1.0 + C3 * y)).powf(M2)
    }

    fn hlg_to_scene(e: f64) -> f64 {
        if e <= 0.5 {
            e * e / 3.0
        } else {
            (((e - HLG_C) / HLG_A).exp() + HLG_B) / 12.0
        }
    }

    fn scene_to_hlg(s: f64) -> f64 {
        if s <= 1.0 / 12.0 {
            (3.0 * s).sqrt()
        } else {
            HLG_A * (12.0 * s - HLG_B).ln() + HLG_C
        }
    }

    fn luma2020(c: [f64; 3]) -> f64 {
        0.2627 * c[0] + 0.6780 * c[1] + 0.0593 * c[2]
    }

    /// HLG signal to display nits: inverse OETF, then the 1000-nit OOTF.
    fn hlg_to_nits(e: [f64; 3]) -> [f64; 3] {
        let s = e.map(hlg_to_scene);
        let ys = luma2020(s);
        s.map(|c| 1000.0 * ys.powf(0.2) * c)
    }

    /// Display nits to HLG signal, the exact inverse of [`hlg_to_nits`].
    fn nits_to_hlg(d: [f64; 3]) -> [f64; 3] {
        let yd = luma2020(d);
        if yd <= 0.0 {
            return [0.0; 3];
        }
        let ys = (yd / 1000.0).powf(1.0 / 1.2);
        d.map(|c| scene_to_hlg(c / (1000.0 * ys.powf(0.2))))
    }

    /// The BT.2390 EETF on one value in nits, 1000-nit source to 203.
    fn eetf(m: f64) -> f64 {
        let peak = nits_to_pq(1000.0);
        let max_lum = nits_to_pq(203.0) / peak;
        let ks = 1.5 * max_lum - 0.5;
        let e1 = nits_to_pq(m.min(1000.0)) / peak;
        let e2 = if e1 < ks {
            e1
        } else {
            let t = (e1 - ks) / (1.0 - ks);
            let (t2, t3) = (t * t, t * t * t);
            (2.0 * t3 - 3.0 * t2 + 1.0) * ks
                + (t3 - 2.0 * t2 + t) * (1.0 - ks)
                + (-2.0 * t3 + 3.0 * t2) * max_lum
        };
        pq_to_nits(e2 * peak)
    }

    /// Where the EETF stops being the identity, in nits.
    fn knee_nits() -> f64 {
        let peak = nits_to_pq(1000.0);
        let ks = 1.5 * nits_to_pq(203.0) / peak - 0.5;
        pq_to_nits(ks * peak)
    }

    fn tone_map(nits: [f64; 3]) -> [f64; 3] {
        let m = nits[0].max(nits[1]).max(nits[2]);
        if m <= 0.0 {
            return [0.0; 3];
        }
        let ratio = eetf(m) / m;
        nits.map(|c| c * ratio / 203.0)
    }

    fn bt2020_to_bt709(c: [f64; 3]) -> [f64; 3] {
        BT2020_TO_BT709.map(|r| (r[0] * c[0] + r[1] * c[1] + r[2] * c[2]).max(0.0))
    }

    fn srgb_to_linear(c: f64) -> f64 {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    fn linear_to_srgb(c: f64) -> f64 {
        if c <= 0.0031308 {
            c * 12.92
        } else {
            1.055 * c.powf(1.0 / 2.4) - 0.055
        }
    }

    /// Linear BT.709 light to 0..255 output levels, unrounded.
    fn levels(lin: [f64; 3]) -> [f64; 3] {
        lin.map(|c| linear_to_srgb(c.clamp(0.0, 1.0)) * 255.0)
    }

    /// The shader for one flat NV12 color, ungraded: 8-bit Y, Cb, Cr in,
    /// output levels out.
    fn mirror(yuv: [u8; 3], limited: bool, matrix: ColorMatrix, transfer: Transfer) -> [f64; 3] {
        let mut y = yuv[0] as f64 / 255.0;
        let mut u = (yuv[1] as f64 - 128.0) / 255.0;
        let mut v = (yuv[2] as f64 - 128.0) / 255.0;
        if limited {
            y = (y * 255.0 - 16.0) / 219.0;
            u *= 255.0 / 224.0;
            v *= 255.0 / 224.0;
        }
        let y = y.clamp(0.0, 1.0);
        let rgb = match matrix {
            ColorMatrix::Bt2020 => [
                y + 1.4746 * v,
                y - 0.16455312684366 * u - 0.57135312684366 * v,
                y + 1.8814 * u,
            ],
            ColorMatrix::Bt709 => [
                y + 1.5748 * v,
                y - 0.18732 * u - 0.46812 * v,
                y + 1.8556 * u,
            ],
            ColorMatrix::Bt601 => [
                y + 1.402 * v,
                y - 0.344136 * u - 0.714136 * v,
                y + 1.772 * u,
            ],
        }
        .map(|c| c.clamp(0.0, 1.0));
        let lin = match transfer {
            Transfer::Sdr => rgb.map(srgb_to_linear),
            Transfer::Pq => tone_map(rgb.map(pq_to_nits)),
            Transfer::Hlg => tone_map(hlg_to_nits(rgb)),
        };
        let lin = if matrix == ColorMatrix::Bt2020 {
            bt2020_to_bt709(lin)
        } else {
            lin
        };
        levels(lin)
    }

    fn near(a: f64, b: f64, tol: f64) -> bool {
        (a - b).abs() <= tol
    }

    #[test]
    fn pq_signals_land_on_known_nits() {
        for (e, nits) in [(0.5081, 100.0), (0.5807, 203.0), (0.7518, 1000.0)] {
            let got = pq_to_nits(e);
            assert!(near(got, nits, nits * 0.005), "PQ {e} gave {got} nits");
            assert!(near(nits_to_pq(got), e, 1e-9), "PQ round trip at {e}");
        }
        assert_eq!(pq_to_nits(0.0), 0.0);
        assert!(near(pq_to_nits(1.0), 10000.0, 1e-6));
    }

    #[test]
    fn hlg_signals_land_on_known_light() {
        assert!(near(hlg_to_scene(0.5), 1.0 / 12.0, 1e-12));
        // The two halves of the inverse OETF meet at 0.5.
        assert!(near(hlg_to_scene(0.5 + 1e-9), 1.0 / 12.0, 1e-8));
        let gray = hlg_to_nits([0.75; 3]);
        for c in gray {
            assert!(near(c, 203.0, 2.0), "HLG 0.75 gray gave {c} nits");
        }
        assert!(near(hlg_to_nits([1.0; 3])[0], 1000.0, 1.0));
        let d = [60.0, 5.0, 5.0];
        let back = hlg_to_nits(nits_to_hlg(d));
        for i in 0..3 {
            assert!(near(back[i], d[i], 1e-6), "HLG round trip {back:?}");
        }
    }

    #[test]
    fn the_tone_curve_is_the_identity_under_the_knee_and_lands_1000_on_203() {
        let knee = knee_nits();
        eprintln!("EETF knee: {knee:.2} nits");
        assert!((80.0..100.0).contains(&knee), "knee at {knee}");
        let mut m = 0.01;
        while m < knee {
            assert!(near(eetf(m), m, m * 1e-9), "not the identity at {m}");
            m *= 1.05;
        }
        // Continuous at the knee.
        let (lo, hi) = (eetf(knee * (1.0 - 1e-9)), eetf(knee * (1.0 + 1e-9)));
        assert!(near(lo, hi, 1e-5), "jump at the knee: {lo} vs {hi}");
        // Monotonic over the whole range.
        let mut last = 0.0;
        for i in 0..=24_000 {
            let out = eetf(i as f64 * 0.05);
            assert!(out >= last, "falls at {} nits", i as f64 * 0.05);
            last = out;
        }
        assert!(near(eetf(1000.0), 203.0, 1e-6));
        assert!(near(eetf(4000.0), 203.0, 1e-6));
        // So 1000 nits is exactly white after the scale.
        assert!(near(tone_map([1000.0; 3])[0], 1.0, 1e-8));
    }

    #[test]
    fn the_gamut_matrix_keeps_white_white() {
        for c in bt2020_to_bt709([1.0; 3]) {
            assert!(near(c, 1.0, 2e-6), "white became {c}");
        }
        assert_eq!(bt2020_to_bt709([0.0; 3]), [0.0; 3]);
    }

    // ── The shader on a GPU ────────────────────────────────────────────────

    fn headless() -> Option<(wgpu::Device, wgpu::Queue)> {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let adapter =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
                .ok()?;
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()
    }

    fn have_ffmpeg() -> bool {
        Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    const CELL: u32 = 8;

    /// An NV12 frame of flat `CELL`-pixel squares, `cols` to a row.
    fn cells_frame(
        cells: &[[u8; 3]],
        cols: u32,
        limited: bool,
        matrix: ColorMatrix,
        transfer: Transfer,
    ) -> Nv12Frame {
        let rows = (cells.len() as u32).div_ceil(cols);
        let (w, h) = (cols * CELL, rows * CELL);
        let at = |x: u32, y: u32| cells.get(((y / CELL) * cols + x / CELL) as usize);
        let mut y_plane = Vec::with_capacity((w * h) as usize);
        for y in 0..h {
            for x in 0..w {
                y_plane.push(at(x, y).map_or(0, |c| c[0]));
            }
        }
        let mut uv = Vec::with_capacity((w * h / 2) as usize);
        for y in (0..h).step_by(2) {
            for x in (0..w).step_by(2) {
                let c = at(x, y).copied().unwrap_or([0, 128, 128]);
                uv.extend_from_slice(&[c[1], c[2]]);
            }
        }
        Nv12Frame {
            pts_us: 0,
            width: w,
            height: h,
            y: y_plane,
            uv,
            matrix,
            transfer,
            limited_range: limited,
        }
    }

    /// The rendered color at the middle of each cell.
    fn cell_colors(rgba: &[u8], frame: &Nv12Frame, cols: u32, n: usize) -> Vec<[u8; 3]> {
        (0..n as u32)
            .map(|i| {
                let (x, y) = ((i % cols) * CELL + CELL / 2, (i / cols) * CELL + CELL / 2);
                let o = ((y * frame.width + x) * 4) as usize;
                [rgba[o], rgba[o + 1], rgba[o + 2]]
            })
            .collect()
    }

    /// Renders `cells` through the real shader, ungraded, and returns the
    /// color at the middle of each.
    fn render_cells(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        cells: &[[u8; 3]],
        limited: bool,
        matrix: ColorMatrix,
        transfer: Transfer,
    ) -> Vec<[u8; 3]> {
        let cols = 32;
        let frame = cells_frame(cells, cols, limited, matrix, transfer);
        let mut r = FrameRenderer::new(device, queue, frame.width, frame.height).expect("renderer");
        let rgba = r
            .render(&frame, [0.0, 0.0, 1.0, 1.0], &GradeParams::default())
            .expect("render");
        cell_colors(rgba, &frame, cols, cells.len())
    }

    /// A grid of luma values under a spread of chroma pairs.
    fn grid_cells() -> Vec<[u8; 3]> {
        let chroma = [
            (128, 128),
            (110, 150),
            (150, 110),
            (90, 96),
            (170, 200),
            (128, 60),
            (60, 200),
            (200, 128),
        ];
        let mut cells = Vec::new();
        for y in (0..=255u8).step_by(5) {
            for (u, v) in chroma {
                cells.push([y, u, v]);
            }
        }
        cells
    }

    /// The worst difference between the shader and the mirror, in levels,
    /// over [`grid_cells`] in full and limited range.
    fn worst_against_mirror(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        matrix: ColorMatrix,
        transfer: Transfer,
    ) -> f64 {
        let cells = grid_cells();
        let mut worst = 0.0f64;
        for limited in [true, false] {
            let got = render_cells(device, queue, &cells, limited, matrix, transfer);
            for (c, g) in cells.iter().zip(&got) {
                let want = mirror(*c, limited, matrix, transfer);
                for i in 0..3 {
                    let d = (g[i] as f64 - want[i]).abs();
                    if d > worst {
                        worst = d;
                        eprintln!(
                            "{matrix:?} {transfer:?} limited={limited} YCbCr {c:?}: \
                             shader {g:?}, mirror {want:.2?}"
                        );
                    }
                }
            }
        }
        worst
    }

    /// PQ, HLG and BT.2020 SDR through the real shader, full and limited
    /// range, against the mirror: within 2 levels everywhere.
    #[test]
    fn the_shader_matches_the_mirror() {
        let Some((device, queue)) = headless() else {
            eprintln!("the_shader_matches_the_mirror: no wgpu adapter — skipped");
            return;
        };
        let mut worst = 0.0f64;
        for transfer in [Transfer::Pq, Transfer::Hlg, Transfer::Sdr] {
            worst = worst.max(worst_against_mirror(
                &device,
                &queue,
                ColorMatrix::Bt2020,
                transfer,
            ));
        }
        eprintln!("HDR shader vs mirror: worst {worst:.2} levels");
        assert!(worst <= 2.0, "{worst:.2} levels from the mirror");
    }

    /// BT.601 and BT.709 SDR frames match the mirror within 1 level.
    #[test]
    fn sdr_frames_match_the_mirror() {
        let Some((device, queue)) = headless() else {
            eprintln!("sdr_frames_match_the_mirror: no wgpu adapter — skipped");
            return;
        };
        let mut worst = 0.0f64;
        for matrix in [ColorMatrix::Bt601, ColorMatrix::Bt709] {
            worst = worst.max(worst_against_mirror(&device, &queue, matrix, Transfer::Sdr));
        }
        eprintln!("SDR shader vs mirror: worst {worst:.2} levels");
        assert!(worst <= 1.0, "{worst:.2} levels from the mirror");
    }

    /// Chroma at 128 is no color: every luma renders as a neutral gray, for
    /// every matrix and transfer, full and limited range.
    #[test]
    fn neutral_chroma_renders_neutral_gray() {
        let Some((device, queue)) = headless() else {
            eprintln!("neutral_chroma_renders_neutral_gray: no wgpu adapter — skipped");
            return;
        };
        let cells: Vec<[u8; 3]> = (0..=255u8).map(|y| [y, 128, 128]).collect();
        let cases = [
            (ColorMatrix::Bt601, Transfer::Sdr),
            (ColorMatrix::Bt709, Transfer::Sdr),
            (ColorMatrix::Bt2020, Transfer::Sdr),
            (ColorMatrix::Bt2020, Transfer::Pq),
            (ColorMatrix::Bt2020, Transfer::Hlg),
        ];
        for (matrix, transfer) in cases {
            for limited in [true, false] {
                let got = render_cells(&device, &queue, &cells, limited, matrix, transfer);
                for (c, g) in cells.iter().zip(&got) {
                    assert!(
                        g[0] == g[1] && g[1] == g[2],
                        "{matrix:?} {transfer:?} limited={limited} Y {}: {g:?}",
                        c[0]
                    );
                }
            }
        }
    }

    /// SDR frames move by at most 2 levels from the shader before HDR and
    /// the chroma fix, run through the same pipeline: nothing but the
    /// chroma center changed for them.
    #[test]
    fn sdr_frames_stay_within_2_levels_of_before() {
        let Some((device, queue)) = headless() else {
            eprintln!("sdr_frames_stay_within_2_levels_of_before: no wgpu adapter — skipped");
            return;
        };
        let (w, h) = (256u32, 128u32);
        let y: Vec<u8> = (0..w * h)
            .map(|i| ((i % w) as u8).wrapping_add(((i / w) * 37) as u8))
            .collect();
        let uv: Vec<u8> = (0..w * h / 2)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        let mut worst = 0u8;
        for matrix in [ColorMatrix::Bt601, ColorMatrix::Bt709] {
            for limited in [true, false] {
                let frame = Nv12Frame {
                    pts_us: 0,
                    width: w,
                    height: h,
                    y: y.clone(),
                    uv: uv.clone(),
                    matrix,
                    transfer: Transfer::Sdr,
                    limited_range: limited,
                };
                let mut now = FrameRenderer::new(&device, &queue, w, h).expect("renderer");
                let mut before = FrameRenderer::with_shader(&device, &queue, w, h, PRE_HDR_WGSL)
                    .expect("the pre-HDR renderer");
                let window = [0.0, 0.0, 1.0, 1.0];
                let grade = GradeParams::default();
                let a = now.render(&frame, window, &grade).expect("render").to_vec();
                let b = before.render(&frame, window, &grade).expect("render");
                for (x, y) in a.iter().zip(b) {
                    worst = worst.max(x.abs_diff(*y));
                }
            }
        }
        eprintln!("SDR vs the pre-HDR shader: worst {worst} levels");
        assert!(worst <= 2, "{worst} levels from before");
    }

    // ── The whole decode against ffmpeg ────────────────────────────────────

    const PATCH: u32 = 40;
    const PATCH_W: u32 = 320;
    const PATCH_H: u32 = 160;

    /// The patch clip's squares, in BT.2020 display nits: grays, then colors
    /// under 80 nits.
    fn patches() -> Vec<[f64; 3]> {
        let mut out: Vec<[f64; 3]> = [
            0.0, 2.0, 10.0, 20.0, 50.0, 80.0, 203.0, 500.0, 1000.0, 1.0, 5.0, 30.0, 40.0, 60.0,
            70.0, 300.0,
        ]
        .iter()
        .map(|n| [*n; 3])
        .collect();
        out.extend([
            [40.0, 30.0, 20.0],
            [20.0, 30.0, 40.0],
            [30.0, 20.0, 40.0],
            [10.0, 20.0, 10.0],
            [50.0, 45.0, 5.0],
            [60.0, 5.0, 5.0],
            [5.0, 5.0, 60.0],
            [70.0, 45.0, 30.0],
            [5.0, 60.0, 5.0],
            [60.0, 60.0, 5.0],
            [5.0, 60.0, 60.0],
            [60.0, 5.0, 60.0],
            [25.0, 25.0, 25.0],
            [3.0, 6.0, 9.0],
            [80.0, 10.0, 10.0],
            [15.0, 40.0, 70.0],
        ]);
        out
    }

    /// A 1 s lossless 10-bit HEVC clip of [`patches`] at exact PQ or HLG
    /// code values, tagged BT.2020.
    fn patch_clip(dir: &Path, transfer: Transfer) -> std::path::PathBuf {
        let trc = match transfer {
            Transfer::Pq => "smpte2084",
            _ => "arib-std-b67",
        };
        let codes: Vec<[u16; 3]> = patches()
            .iter()
            .map(|d| {
                let e = match transfer {
                    Transfer::Pq => d.map(nits_to_pq),
                    _ => nits_to_hlg(*d),
                };
                let y = luma2020(e);
                let (cb, cr) = ((e[2] - y) / 1.8814, (e[0] - y) / 1.4746);
                [64.0 + 876.0 * y, 512.0 + 896.0 * cb, 512.0 + 896.0 * cr].map(|c| c.round() as u16)
            })
            .collect();
        let mut raw = Vec::new();
        for (plane, scale) in [(0usize, 1u32), (1, 2), (2, 2)] {
            for y in 0..PATCH_H / scale {
                for x in 0..PATCH_W / scale {
                    let i = (y * scale / PATCH) * (PATCH_W / PATCH) + x * scale / PATCH;
                    raw.extend_from_slice(&codes[i as usize][plane].to_le_bytes());
                }
            }
        }
        let raw_path = dir.join(format!("patch-{trc}.yuv"));
        std::fs::write(&raw_path, raw).expect("writing the raw frame");
        let dest = dir.join(format!("patch-{trc}.mp4"));
        let tags = format!(
            "loop=loop=23:size=1:start=0,\
             setparams=range=tv:color_primaries=bt2020:color_trc={trc}:colorspace=bt2020nc"
        );
        let ok = Command::new("ffmpeg")
            .args(["-hide_banner", "-v", "error", "-y", "-f", "rawvideo"])
            .args(["-pix_fmt", "yuv420p10le", "-s", "320x160", "-r", "24", "-i"])
            .arg(&raw_path)
            .args(["-vf", &tags, "-c:v", "libx265"])
            .args(["-x265-params", "lossless=1:log-level=error"])
            .args(["-pix_fmt", "yuv420p10le", "-color_primaries", "bt2020"])
            .args([
                "-color_trc",
                trc,
                "-colorspace",
                "bt2020nc",
                "-color_range",
                "tv",
            ])
            .arg(&dest)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "encoding the {trc} patch clip");
        let out = Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v", "-show_entries"])
            .args([
                "stream=color_transfer,color_primaries,color_space",
                "-of",
                "compact",
            ])
            .arg(&dest)
            .output()
            .expect("ffprobe");
        let tags = String::from_utf8_lossy(&out.stdout);
        for want in [
            format!("color_transfer={trc}"),
            "color_primaries=bt2020".into(),
            "color_space=bt2020nc".into(),
        ] {
            assert!(tags.contains(&want), "{trc} clip tags: {tags}");
        }
        dest
    }

    /// ffmpeg's own HDR → SDR conversion of the clip's first frame, with no
    /// tone curve (clip), as RGB.
    fn ffmpeg_reference(clip: &Path, dir: &Path) -> Vec<u8> {
        let raw = dir.join("reference.rgb");
        let ok = Command::new("ffmpeg")
            .args(["-hide_banner", "-v", "error", "-y", "-i"])
            .arg(clip)
            .args(["-frames:v", "1", "-vf"])
            .arg(
                "zscale=t=linear:npl=203,format=gbrpf32le,zscale=p=bt709,\
                 tonemap=tonemap=clip:desat=0,zscale=t=iec61966-2-1:m=bt709:r=pc,format=rgb24",
            )
            .args(["-f", "rawvideo"])
            .arg(&raw)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "ffmpeg's reference conversion");
        std::fs::read(&raw).expect("reading the reference")
    }

    /// The mean color of the middle of patch `i` in an image `stride`
    /// bytes per pixel.
    fn patch_mean(px: &[u8], stride: usize, i: usize) -> [f64; 3] {
        let cols = (PATCH_W / PATCH) as usize;
        let (x0, y0) = ((i % cols) * PATCH as usize, (i / cols) * PATCH as usize);
        let mut sum = [0.0; 3];
        let mut n = 0.0;
        for y in y0 + 10..y0 + 30 {
            for x in x0 + 10..x0 + 30 {
                let o = (y * PATCH_W as usize + x) * stride;
                for c in 0..3 {
                    sum[c] += px[o + c] as f64;
                }
                n += 1.0;
            }
        }
        sum.map(|s| s / n)
    }

    /// `grab_frame` (what saving or printing a frame uses) on PQ and HLG
    /// patch clips against ffmpeg's conversion, on the patches at or under
    /// 80 nits where the tone curve is the identity, and against the
    /// patches' own definition. zimg's HLG decode raises each channel to 1.2
    /// rather than applying the BT.2100 OOTF on luminance, so it agrees with
    /// BT.2100 on grays only, and HLG colors are held to the definition.
    #[test]
    fn a_patch_clip_matches_ffmpeg_under_the_knee() {
        if !have_ffmpeg() {
            eprintln!("a_patch_clip_matches_ffmpeg: no ffmpeg — skipped");
            return;
        }
        let Some((device, queue)) = headless() else {
            eprintln!("a_patch_clip_matches_ffmpeg: no wgpu adapter — skipped");
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        for transfer in [Transfer::Pq, Transfer::Hlg] {
            let clip = patch_clip(dir.path(), transfer);
            let (w, h, rgba) =
                super::super::grab_frame(&clip, 0, &device, &queue).expect("grab_frame");
            assert_eq!((w, h), (PATCH_W, PATCH_H));
            let reference = ffmpeg_reference(&clip, dir.path());
            let (mut vs_ffmpeg, mut vs_definition) = (0.0f64, 0.0f64);
            for (i, d) in patches().iter().enumerate() {
                let ours = patch_mean(&rgba, 4, i);
                let gray = d[0] == d[1] && d[1] == d[2];
                if gray && (d[0] == 203.0 || d[0] == 1000.0) {
                    eprintln!("{transfer:?} gray {} nits → {ours:.1?}", d[0]);
                }
                if d.iter().any(|c| *c > 80.0) {
                    continue;
                }
                let defined = levels(bt2020_to_bt709(d.map(|c| c / 203.0)));
                let theirs = patch_mean(&reference, 3, i);
                let to_ffmpeg = transfer == Transfer::Pq || gray;
                let dd = (0..3)
                    .map(|c| (ours[c] - defined[c]).abs())
                    .fold(0.0, f64::max);
                let df = (0..3)
                    .map(|c| (ours[c] - theirs[c]).abs())
                    .fold(0.0, f64::max);
                if dd > 6.0 || (to_ffmpeg && df > 6.0) {
                    eprintln!(
                        "{transfer:?} {d:?}: ours {ours:.1?}, defined {defined:.1?}, \
                         ffmpeg {theirs:.1?}"
                    );
                }
                vs_definition = vs_definition.max(dd);
                if to_ffmpeg {
                    vs_ffmpeg = vs_ffmpeg.max(df);
                }
            }
            eprintln!(
                "{transfer:?}: worst {vs_ffmpeg:.2} levels from ffmpeg, \
                 {vs_definition:.2} from the definition"
            );
            assert!(
                vs_ffmpeg <= 6.0,
                "{transfer:?}: {vs_ffmpeg:.2} levels from ffmpeg"
            );
            assert!(
                vs_definition <= 6.0,
                "{transfer:?}: {vs_definition:.2} levels from the definition"
            );
        }
    }

    /// The frame shader as it was before HDR and the chroma fix, for the
    /// guard that SDR frames moved by the chroma center only.
    const PRE_HDR_WGSL: &str = r#"
struct Uniforms {
    params: vec4<f32>,
    grade_a: vec4<f32>,
    grade_b: vec4<f32>,
    // Dest-UV -> source-UV affine (§6.4 framing: crop/nudge/rotate/scale).
    uv_mat: vec4<f32>,   // row-major 2x2: a, b, c, d
    uv_off: vec4<f32>,   // offset in .xy
    // Source rect in source UV (x0, y0, x1, y1); outside renders black.
    bounds: vec4<f32>,
};

@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var tex_y: texture_2d<f32>;
@group(0) @binding(2) var tex_uv: texture_2d<f32>;
@group(0) @binding(3) var samp: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {
    // Fullscreen triangle over the callback viewport.
    var out: VsOut;
    let x = f32(i32(vi & 1u) * 4 - 1);
    let y = f32(i32(vi & 2u) * 2 - 1);
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    out.uv = vec2<f32>((x + 1.0) * 0.5, 1.0 - (y + 1.0) * 0.5);
    return out;
}

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let lo = c / 12.92;
    let hi = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(hi, lo, c <= vec3<f32>(0.04045));
}

fn linear_to_srgb(c: vec3<f32>) -> vec3<f32> {
    let lo = c * 12.92;
    let hi = 1.055 * pow(c, vec3<f32>(1.0 / 2.4)) - 0.055;
    return select(hi, lo, c <= vec3<f32>(0.0031308));
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let suv = vec2<f32>(
        u.uv_mat.x * in.uv.x + u.uv_mat.y * in.uv.y + u.uv_off.x,
        u.uv_mat.z * in.uv.x + u.uv_mat.w * in.uv.y + u.uv_off.y,
    );
    // Outside the source rect (§6.4 fit letterbox / rotation corners): black.
    // Computed as a multiply (not an early return) so textureSample stays in
    // uniform control flow.
    var inside = 1.0;
    if (suv.x < u.bounds.x || suv.y < u.bounds.y ||
        suv.x > u.bounds.z || suv.y > u.bounds.w) {
        inside = 0.0;
    }
    var y = textureSample(tex_y, samp, clamp(suv, u.bounds.xy, u.bounds.zw)).r;
    var uv = textureSample(tex_uv, samp, clamp(suv, u.bounds.xy, u.bounds.zw)).rg - vec2<f32>(0.5, 0.5);

    // Limited (studio) range expansion.
    if (u.params.x > 0.5) {
        y = (y * 255.0 - 16.0) / 219.0;
        uv = uv * (255.0 / 224.0);
    }
    y = clamp(y, 0.0, 1.0);

    // BT.709 / BT.601 YCbCr → gamma-encoded RGB (§4.1).
    var rgb: vec3<f32>;
    if (u.params.z > 0.5) {
        rgb = vec3<f32>(
            y + 1.5748 * uv.y,
            y - 0.18732 * uv.x - 0.46812 * uv.y,
            y + 1.8556 * uv.x,
        );
    } else {
        rgb = vec3<f32>(
            y + 1.402 * uv.y,
            y - 0.344136 * uv.x - 0.714136 * uv.y,
            y + 1.772 * uv.x,
        );
    }
    rgb = clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));

    // Linear light: the §15 color grade, then fade multiply (§4.2).
    // grade_a = exposure, contrast, saturation, temperature;
    // grade_b = tint, highlights, shadows, vibrance — all identity-neutral.
    var lin = srgb_to_linear(rgb);
    lin = lin * exp2(u.grade_a.x);                       // exposure (stops)
    // White balance: opposing R/B gains for temperature, G gain for tint.
    lin = lin * vec3<f32>(
        1.0 + 0.25 * u.grade_a.w,
        1.0 - 0.10 * u.grade_b.x,
        1.0 - 0.25 * u.grade_a.w,
    );
    lin = max(lin, vec3<f32>(0.0));
    // Highlights / shadows recovery: luma-weighted gains, mid-gray pivot.
    let l0 = dot(lin, vec3<f32>(0.2126, 0.7152, 0.0722));
    let wh = smoothstep(0.18, 1.0, l0);
    let ws = 1.0 - smoothstep(0.0, 0.35, l0);
    lin = lin * (1.0 + u.grade_b.y * wh) * (1.0 + u.grade_b.z * ws);
    lin = (lin - vec3<f32>(0.18)) * u.grade_a.y + vec3<f32>(0.18); // contrast @ mid-gray
    lin = max(lin, vec3<f32>(0.0));
    // Saturation, then vibrance (weighted toward less-saturated pixels).
    let luma = dot(lin, vec3<f32>(0.2126, 0.7152, 0.0722));
    lin = mix(vec3<f32>(luma), lin, u.grade_a.z);        // saturation
    let mx = max(lin.r, max(lin.g, lin.b));
    let chroma = (mx - min(lin.r, min(lin.g, lin.b))) / max(mx, 1e-4);
    lin = mix(vec3<f32>(luma), lin, 1.0 + u.grade_b.w * (1.0 - chroma));
    lin = lin * u.params.y * inside;                     // fade to black + letterbox
    lin = clamp(lin, vec3<f32>(0.0), vec3<f32>(1.0));

    return vec4<f32>(linear_to_srgb(lin), 1.0);
}
"#;
}
