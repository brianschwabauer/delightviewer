//! The colour grade (§4.5, §6 M4): the panel, and the live GPU preview.
//!
//! **The M4 spike, decided.** §4.5 left the choice open between an RGBA
//! variant of dv-playback's frame shader and "a tiny second WGSL pipeline
//! sharing `GradeParams` packing". It is the second one, and the reason is
//! that `FRAME_WGSL` is not merely NV12-flavoured — it *starts* from two
//! planes and a YCbCr matrix, and there is no still in this viewer that has
//! either. Feeding it a fake Y and UV pair to reach a grade block would be a
//! conversion in both directions to avoid writing thirty lines of WGSL.
//!
//! What must not drift is pinned instead:
//! - the parameters are `dv_core::model::GradeParams`, not a copy;
//! - the uniform block is **`dv_playback::frame_shader::FrameUniforms`
//!   itself**, written with `set_grade` and `to_bytes`, so `grade_a`/`grade_b`
//!   are at dv-playback's offsets, in dv-playback's order, by construction;
//! - the grade body below is `FRAME_WGSL`'s, statement for statement, and
//!   `dlv_doc::grade` is the same statements again in Rust — with a tolerance
//!   test (`tests::cpu_matches_gpu`) that renders a gradient through both and
//!   asserts they agree to within 2/255 (§7 risk 6, §8).
//!
//! The preview is a pass over the whole picture into an offscreen RGBA
//! texture, registered with egui exactly as `video.rs` registers a converted
//! frame — from `app.rs`'s point of view a graded still is a `TextureId` of
//! known size, which is what a decoded JPEG already was. It runs when the
//! parameters change, not per frame, and an identity grade runs nothing at all
//! and hands the picture straight back (§4.5's "free when untouched").

use std::path::{Path, PathBuf};

use egui_wgpu::wgpu;

use dlv_doc::grade::GradeParams;
use dv_playback::frame_shader::FrameUniforms;

use super::EditState;

/// egui samples user textures as sRGB-encoded ("gamma") values and the shader
/// ends by encoding sRGB — so the target is `Unorm`, not `UnormSrgb`, and no
/// conversion happens twice. Same reasoning as `video.rs`.
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// The grade block, lifted verbatim from `dv-playback`'s `FRAME_WGSL`. The
/// only differences are the input (a sampled RGBA texel instead of a decoded
/// YCbCr triple) and the output's alpha, which a still can have and a video
/// frame cannot.
pub const GRADE_WGSL: &str = r#"
struct Uniforms {
    params: vec4<f32>,
    grade_a: vec4<f32>,
    grade_b: vec4<f32>,
    uv_mat: vec4<f32>,
    uv_off: vec4<f32>,
    bounds: vec4<f32>,
};

@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {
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
    let texel = textureSample(tex, samp, in.uv);
    var lin = srgb_to_linear(clamp(texel.rgb, vec3<f32>(0.0), vec3<f32>(1.0)));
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
    lin = clamp(lin, vec3<f32>(0.0), vec3<f32>(1.0));
    return vec4<f32>(linear_to_srgb(lin), texel.a);
}
"#;

/// A graded picture ready to draw.
#[derive(Clone, Copy)]
pub struct GradedTex {
    pub id: egui::TextureId,
    pub width: u32,
    pub height: u32,
}

struct Source {
    path: PathBuf,
    view: wgpu::TextureView,
    width: u32,
    height: u32,
}

struct Target {
    /// Held to keep the texture alive behind `view`, which is what egui
    /// samples. Read only by the tolerance test.
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    id: egui::TextureId,
    width: u32,
    height: u32,
}

/// The preview pipeline. One per app; it holds at most one source picture and
/// one graded copy of it, both freed when edit mode ends.
pub struct GradePreview {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    source: Option<Source>,
    target: Option<Target>,
    /// The parameters already rendered into `target`.
    current: Option<GradeParams>,
}

impl GradePreview {
    pub fn new(device: &wgpu::Device) -> GradePreview {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("dlv-grade"),
            source: wgpu::ShaderSource::Wgsl(GRADE_WGSL.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("dlv-grade-bind"),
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
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("dlv-grade-pipeline"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("dlv-grade"),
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
                    format: FORMAT,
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
        // Nearest, not linear: the pass is 1:1 (target size == source size), so
        // filtering could only blur, and the *view* transform is where a
        // magnified pixel gets its smoothing.
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("dlv-grade-sampler"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        GradePreview {
            pipeline,
            layout,
            sampler,
            source: None,
            target: None,
            current: None,
        }
    }

    /// The graded picture for `params`, rendering it if the parameters (or the
    /// picture) have changed. `None` means "identity — draw the original", the
    /// fast path §4.5 asks to keep free.
    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        renderer: &mut egui_wgpu::Renderer,
        path: &Path,
        width: u32,
        height: u32,
        rgba: &[u8],
        params: &GradeParams,
    ) -> Option<GradedTex> {
        if params.is_identity() {
            return None;
        }
        let (width, height) = (width.max(1), height.max(1));
        self.ensure_source(device, queue, path, width, height, rgba);
        self.ensure_target(device, renderer, width, height);
        let (Some(source), Some(target)) = (&self.source, &self.target) else {
            return None;
        };
        if self.current.as_ref() == Some(params) {
            return Some(GradedTex {
                id: target.id,
                width: target.width,
                height: target.height,
            });
        }

        let mut uniforms = FrameUniforms::new(false, 1.0, true);
        uniforms.set_grade(params);
        let bytes = uniforms.to_bytes();
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("dlv-grade-uniforms"),
            size: bytes.len() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&buffer, 0, &bytes);
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("dlv-grade-bind"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&source.view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("dlv-grade"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("dlv-grade"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target.view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        queue.submit([encoder.finish()]);
        self.current = Some(*params);
        Some(GradedTex {
            id: target.id,
            width: target.width,
            height: target.height,
        })
    }

    fn ensure_source(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        path: &Path,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) {
        if let Some(s) = &self.source {
            if s.path == path && s.width == width && s.height == height {
                return;
            }
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("dlv-grade-source"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.source = Some(Source {
            path: path.to_path_buf(),
            view: texture.create_view(&wgpu::TextureViewDescriptor::default()),
            width,
            height,
        });
        // A new picture invalidates whatever was graded.
        self.current = None;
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
        self.free_target(renderer);
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("dlv-grade-target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            // COPY_SRC costs nothing when nothing reads it, and it is what
            // lets `tests::cpu_matches_gpu` compare this exact pipeline's
            // output against `dlv_doc::grade` (§7 risk 6).
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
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

    fn free_target(&mut self, renderer: &mut egui_wgpu::Renderer) {
        if let Some(t) = self.target.take() {
            renderer.free_texture(&t.id);
        }
        self.current = None;
    }

    /// The graded texture, for the CPU-vs-GPU tolerance test only.
    #[cfg(test)]
    fn target_texture(&self) -> Option<&wgpu::Texture> {
        self.target.as_ref().map(|t| &t._texture)
    }

    /// Drop both textures and the egui registration — on leaving edit mode, on
    /// navigating away, and on quit. Anything still holding the target's id
    /// must stop drawing it in the same breath (`app.rs::close_grade`).
    pub fn clear(&mut self, renderer: &mut egui_wgpu::Renderer) {
        self.free_target(renderer);
        self.source = None;
    }
}

// ── The panel ──────────────────────────────────────────────────────────────

/// One slider: what it is called, how to read and write it, and its range.
pub struct Slider {
    pub label: &'static str,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    get: fn(&GradeParams) -> f64,
    set: fn(&mut GradeParams, f64),
}

/// The grade panel's rows.
///
/// dv-core calls this "the seven sliders" and then lists eight fields;
/// highlights and shadows are one control in the writing and two in the
/// struct. The panel shows what the struct has, in the order the eye works
/// through a grade: light, then colour, then the ends of the range.
pub const SLIDERS: &[Slider] = &[
    Slider {
        label: "exposure",
        min: -3.0,
        max: 3.0,
        step: 0.1,
        get: |g| g.exposure,
        set: |g, v| g.exposure = v,
    },
    Slider {
        label: "contrast",
        min: 0.5,
        max: 1.5,
        step: 0.02,
        get: |g| g.contrast,
        set: |g, v| g.contrast = v,
    },
    Slider {
        label: "temperature",
        min: -1.0,
        max: 1.0,
        step: 0.02,
        get: |g| g.temperature,
        set: |g, v| g.temperature = v,
    },
    Slider {
        label: "tint",
        min: -1.0,
        max: 1.0,
        step: 0.02,
        get: |g| g.tint,
        set: |g, v| g.tint = v,
    },
    Slider {
        label: "saturation",
        min: 0.0,
        max: 2.0,
        step: 0.02,
        get: |g| g.saturation,
        set: |g, v| g.saturation = v,
    },
    Slider {
        label: "vibrance",
        min: -1.0,
        max: 1.0,
        step: 0.02,
        get: |g| g.vibrance,
        set: |g, v| g.vibrance = v,
    },
    Slider {
        label: "highlights",
        min: -1.0,
        max: 1.0,
        step: 0.02,
        get: |g| g.highlights,
        set: |g, v| g.highlights = v,
    },
    Slider {
        label: "shadows",
        min: -1.0,
        max: 1.0,
        step: 0.02,
        get: |g| g.shadows,
        set: |g, v| g.shadows = v,
    },
];

impl Slider {
    pub fn value(&self, g: &GradeParams) -> f64 {
        (self.get)(g)
    }

    /// Where the knob sits, 0–1.
    pub fn fraction(&self, g: &GradeParams) -> f32 {
        (((self.get)(g) - self.min) / (self.max - self.min)).clamp(0.0, 1.0) as f32
    }

    pub fn nudge(&self, g: &mut GradeParams, steps: f64) {
        let v = ((self.get)(g) + steps * self.step).clamp(self.min, self.max);
        // Snap to the step grid so a slider walked up and down lands back on
        // its identity value exactly, rather than at 1.0000001.
        let snapped = (v / self.step).round() * self.step;
        (self.set)(g, snapped.clamp(self.min, self.max));
    }

    /// Put this one slider back where it started. `false` when it was already
    /// there, so a double-click on an untouched row costs no undo step.
    pub fn reset(&self, g: &mut GradeParams) -> bool {
        let neutral = (self.get)(&GradeParams::default());
        if (self.get)(g) == neutral {
            return false;
        }
        (self.set)(g, neutral);
        true
    }

    pub fn set_fraction(&self, g: &mut GradeParams, f: f32) {
        let v = self.min + (self.max - self.min) * f.clamp(0.0, 1.0) as f64;
        let snapped = (v / self.step).round() * self.step;
        (self.set)(g, snapped.clamp(self.min, self.max));
    }
}

/// Move `steps` along the focused slider. Returns true when something changed,
/// so the caller knows whether to take an undo checkpoint.
pub fn nudge(state: &mut EditState, steps: f64) -> bool {
    let Some(slider) = SLIDERS.get(state.grade_row) else {
        return false;
    };
    let before = state.doc.grade;
    let mut next = before;
    slider.nudge(&mut next, steps);
    if next == before {
        return false;
    }
    // One checkpoint per *gesture* would be nicer than one per keypress, but
    // a snapshot is a struct of eight doubles and the history is bounded.
    state.checkpoint();
    state.doc.grade = next;
    true
}

pub fn focus(state: &mut EditState, delta: i32) {
    let n = SLIDERS.len() as i32;
    state.grade_row = (state.grade_row as i32 + delta).rem_euclid(n) as usize;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn every_slider_has_the_identity_inside_its_range() {
        let g = GradeParams::default();
        for s in SLIDERS {
            let v = s.value(&g);
            assert!(v >= s.min && v <= s.max, "{}: {v}", s.label);
        }
        assert_eq!(SLIDERS.len(), 8);
    }

    /// Walking a slider up and back has to return to the *identity*, or a
    /// grade nobody wanted would keep the fast path switched off forever.
    #[test]
    fn a_slider_walked_up_and_back_is_the_identity_again() {
        for (i, s) in SLIDERS.iter().enumerate() {
            let mut state = EditState::new(Path::new("/tmp/x.png"), crate::edit::Media::Still);
            state.grade_row = i;
            for _ in 0..5 {
                nudge(&mut state, 1.0);
            }
            assert!(!state.doc.grade.is_identity(), "{}", s.label);
            for _ in 0..5 {
                nudge(&mut state, -1.0);
            }
            assert!(
                state.doc.grade.is_identity(),
                "{} did not come back: {:?}",
                s.label,
                state.doc.grade
            );
        }
    }

    #[test]
    fn a_slider_clamps_at_both_ends_and_stops_reporting_change() {
        let mut state = EditState::new(Path::new("/tmp/x.png"), crate::edit::Media::Still);
        state.grade_row = 0; // exposure, ±3
        for _ in 0..200 {
            nudge(&mut state, 1.0);
        }
        assert!((state.doc.grade.exposure - 3.0).abs() < 1e-9);
        assert!(
            !nudge(&mut state, 1.0),
            "a pinned slider still reports change"
        );
    }

    #[test]
    fn focus_wraps_in_both_directions() {
        let mut state = EditState::new(Path::new("/tmp/x.png"), crate::edit::Media::Still);
        focus(&mut state, -1);
        assert_eq!(state.grade_row, SLIDERS.len() - 1);
        focus(&mut state, 1);
        assert_eq!(state.grade_row, 0);
    }

    #[test]
    fn the_fraction_is_zero_at_min_and_one_at_max() {
        let mut g = GradeParams::default();
        for s in SLIDERS {
            (s.set)(&mut g, s.min);
            assert!(s.fraction(&g).abs() < 1e-6, "{}", s.label);
            (s.set)(&mut g, s.max);
            assert!((s.fraction(&g) - 1.0).abs() < 1e-6, "{}", s.label);
        }
    }

    /// **§7 risk 6, and the test M4 exists to pass.** The live preview is
    /// WGSL on the GPU; the saved file is `dlv_doc::grade` on the CPU. If they
    /// disagree, the file is not what was on screen and non-destructive
    /// editing is a lie.
    ///
    /// A gradient fixture — every 8-bit level on the diagonal, plus saturated
    /// and desaturated colour, so every branch of the grade (the smoothsteps,
    /// the chroma divide, the clamps) is exercised — goes through **this
    /// module's real pipeline** and through the CPU port, and the maximum
    /// per-channel difference must be ≤ 2/255 (§8).
    ///
    /// Skipped, loudly, on a machine with no usable adapter: the test is about
    /// the maths agreeing, not about CI having a GPU.
    #[test]
    fn cpu_matches_gpu() {
        let Some((device, queue)) = headless() else {
            eprintln!("cpu_matches_gpu: no wgpu adapter — skipped");
            return;
        };
        let mut renderer =
            egui_wgpu::Renderer::new(&device, FORMAT, egui_wgpu::RendererOptions::default());
        let mut preview = GradePreview::new(&device);
        let (w, h, source) = gradient();

        // Identity plus one grade per slider at both ends, plus two that move
        // everything at once — the interactions are where a port drifts.
        let mut cases: Vec<GradeParams> = Vec::new();
        for (i, _) in SLIDERS.iter().enumerate() {
            for steps in [-8.0, 8.0] {
                let mut g = GradeParams::default();
                SLIDERS[i].nudge(&mut g, steps);
                cases.push(g);
            }
        }
        cases.push(GradeParams {
            exposure: 1.0,
            contrast: 1.3,
            temperature: 0.4,
            tint: -0.3,
            saturation: 1.4,
            vibrance: 0.5,
            highlights: -0.4,
            shadows: 0.6,
        });
        cases.push(GradeParams {
            exposure: -1.5,
            contrast: 0.7,
            temperature: -0.8,
            tint: 0.5,
            saturation: 0.3,
            vibrance: -0.7,
            highlights: 0.9,
            shadows: -0.8,
        });

        let mut worst = 0i32;
        let mut worst_case = String::new();
        for params in &cases {
            preview
                .update(
                    &device,
                    &queue,
                    &mut renderer,
                    Path::new("/gradient"),
                    w,
                    h,
                    &source,
                    params,
                )
                .expect("a non-identity grade renders");
            let gpu = read_back(
                &device,
                &queue,
                preview.target_texture().expect("target"),
                w,
                h,
            );

            let mut cpu = source.clone();
            dlv_doc::grade::apply(&mut cpu, params);

            for (i, (a, b)) in gpu.iter().zip(cpu.iter()).enumerate() {
                // Alpha is passed through by both and is not part of the grade.
                if i % 4 == 3 {
                    assert_eq!(a, b, "alpha changed");
                    continue;
                }
                let delta = (*a as i32 - *b as i32).abs();
                if delta > worst {
                    worst = delta;
                    worst_case = format!(
                        "{params:?} at px {} ch {}: gpu {a} vs cpu {b}",
                        i / 4,
                        i % 4
                    );
                }
            }
        }
        eprintln!(
            "cpu_matches_gpu: {} cases, worst delta {worst}/255",
            cases.len()
        );
        assert!(worst <= 2, "grade drifted by {worst}/255 — {worst_case}");
    }

    /// A device with no surface. `None` when this machine has no adapter.
    fn headless() -> Option<(wgpu::Device, wgpu::Queue)> {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let adapter =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
                .ok()?;
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()
    }

    /// 256 × 4: a full-range gray ramp, a full-range red ramp, a cyan-ish ramp
    /// and a row of half-transparent mid-tones.
    fn gradient() -> (u32, u32, Vec<u8>) {
        let mut out = Vec::with_capacity(256 * 4 * 4);
        for v in 0..256u32 {
            out.extend_from_slice(&[v as u8, v as u8, v as u8, 255]);
        }
        for v in 0..256u32 {
            out.extend_from_slice(&[v as u8, (255 - v) as u8, 30, 255]);
        }
        for v in 0..256u32 {
            out.extend_from_slice(&[20, v as u8, 255 - v as u8, 255]);
        }
        for v in 0..256u32 {
            out.extend_from_slice(&[128, v as u8, 200, 128]);
        }
        (256, 4, out)
    }

    fn read_back(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        texture: &wgpu::Texture,
        w: u32,
        h: u32,
    ) -> Vec<u8> {
        let unpadded = w as usize * 4;
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize;
        let padded = unpadded.div_ceil(align) * align;
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("grade-readback"),
            size: (padded * h as usize) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder =
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded as u32),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([encoder.finish()]);
        let slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            })
            .expect("poll");
        rx.recv().expect("map").expect("map");
        let data = slice.get_mapped_range();
        let mut out = Vec::with_capacity(unpadded * h as usize);
        for row in 0..h as usize {
            out.extend_from_slice(&data[row * padded..row * padded + unpadded]);
        }
        drop(data);
        buffer.unmap();
        out
    }

    /// The WGSL and the Rust port must be the same statements. This is a crude
    /// but load-bearing check that the shader source still *contains* each of
    /// the grade's steps — the numeric proof is `tests/grade_tolerance.rs`,
    /// which needs a GPU.
    #[test]
    fn the_shader_still_carries_every_step_of_the_grade() {
        for needle in [
            "exp2(u.grade_a.x)",
            "1.0 + 0.25 * u.grade_a.w",
            "1.0 - 0.10 * u.grade_b.x",
            "smoothstep(0.18, 1.0, l0)",
            "1.0 - smoothstep(0.0, 0.35, l0)",
            "vec3<f32>(0.18)) * u.grade_a.y",
            "mix(vec3<f32>(luma), lin, u.grade_a.z)",
            "1.0 + u.grade_b.w * (1.0 - chroma)",
        ] {
            assert!(GRADE_WGSL.contains(needle), "missing: {needle}");
        }
    }
}
