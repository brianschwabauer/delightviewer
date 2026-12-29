//! wgpu surface + egui plumbing, kept apart from the event loop in `app.rs`
//! (the shape delightvideo's `dv-app/src/{app,graphics}.rs` settled on).
//!
//! Deliberately not eframe (§2): the viewer owns its render loop so video
//! frames can be drawn as wgpu textures under egui from M2 on, and so the
//! cold-start path (§4.1) can decide exactly what the first frame contains.

use std::cell::Cell;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui_wgpu::wgpu;
use winit::window::Window;

/// Everything that must exist before a pixel can be drawn.
pub struct Gfx {
    pub window: Arc<Window>,
    pub surface: wgpu::Surface<'static>,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub surface_config: wgpu::SurfaceConfiguration,
    pub renderer: egui_wgpu::Renderer,
    pub egui_ctx: egui::Context,
    pub egui_state: egui_winit::State,
    /// When the frame still to come was asked for ([`Gfx::request_redraw`]).
    redraw_asked: Cell<Option<Instant>>,
}

/// How long a frame may be overdue before it runs without the compositor
/// (the window is hidden), so how often a hidden window ticks.
pub const HIDDEN_FRAME: Duration = Duration::from_millis(100);

/// The window background, and the letterbox color behind the image. Near-black
/// but not black — it reads as "a viewer", not as a hole in the screen.
pub const BG: egui::Color32 = egui::Color32::from_rgb(16, 16, 22);

impl Gfx {
    pub fn new(window: Arc<Window>) -> Result<Gfx, GfxError> {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let surface = instance
            .create_surface(window.clone())
            .map_err(|e| GfxError(format!("create surface: {e}")))?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::default(),
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .map_err(|e| GfxError(format!("no suitable adapter: {e}")))?;
        log::debug!("adapter: {:?}", adapter.get_info().name);
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .map_err(|e| GfxError(format!("request device: {e}")))?;

        let size = window.inner_size();
        let mut surface_config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .ok_or_else(|| GfxError("surface not supported by adapter".into()))?;
        surface_config.present_mode = wgpu::PresentMode::AutoVsync;
        // COPY_SRC so `DLV_DEBUG_SHOT` (§8) can read back exactly what was
        // drawn. It costs nothing when nothing reads it, and it is the only
        // way to screenshot the viewer that does not depend on the compositor
        // being unlocked and the window being on top.
        surface_config.usage |= wgpu::TextureUsages::COPY_SRC;
        // egui outputs sRGB-encoded colors; give it a non-sRGB view format.
        let caps = surface.get_capabilities(&adapter);
        if let Some(&fmt) = caps.formats.iter().find(|f| {
            matches!(
                f,
                wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
            )
        }) {
            surface_config.format = fmt;
        }
        surface.configure(&device, &surface_config);

        let egui_ctx = egui::Context::default();
        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            Some(device.limits().max_texture_dimension_2d as usize),
        );
        let renderer = egui_wgpu::Renderer::new(
            &device,
            surface_config.format,
            egui_wgpu::RendererOptions::default(),
        );

        Ok(Gfx {
            window,
            surface,
            device,
            queue,
            surface_config,
            renderer,
            egui_ctx,
            egui_state,
            redraw_asked: Cell::new(None),
        })
    }

    /// Ask for a frame. It comes when the compositor wants one, which for a
    /// hidden window is never: `about_to_wait` runs it after
    /// [`HIDDEN_FRAME`], so a save landing, a media key and the end of a
    /// track are still answered there.
    pub fn request_redraw(&self) {
        if self.redraw_asked.get().is_none() {
            self.redraw_asked.set(Some(Instant::now()));
        }
        self.window.request_redraw();
    }

    /// When the frame still to come was asked for.
    pub fn redraw_asked(&self) -> Option<Instant> {
        self.redraw_asked.get()
    }

    /// The frame asked for is running.
    pub fn frame_started(&self) {
        self.redraw_asked.set(None);
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.surface_config.width = width;
        self.surface_config.height = height;
        self.surface.configure(&self.device, &self.surface_config);
    }

    /// Tessellate and present one egui frame — or, for a hidden window
    /// (`drawn` false), only take in its textures. Returns false when the
    /// surface was unavailable and the caller should ask for another redraw.
    ///
    /// `capture`, when set, writes the frame to that path as a PNG before it
    /// is presented — the `DLV_DEBUG_SHOT` self-test hook (§8).
    pub fn present(
        &mut self,
        full_output: egui::FullOutput,
        drawn: bool,
        capture: Option<&Path>,
    ) -> bool {
        // egui says each texture change once, whether the frame that carried
        // it is drawn or not.
        for (id, delta) in &full_output.textures_delta.set {
            self.renderer
                .update_texture(&self.device, &self.queue, *id, delta);
        }
        let free = full_output.textures_delta.free.clone();
        let ok = if drawn {
            self.paint(full_output, capture)
        } else {
            // What was uploaded is only let go by a submit.
            self.queue.submit([]);
            true
        };
        for id in &free {
            self.renderer.free_texture(id);
        }
        ok
    }

    fn paint(&mut self, full_output: egui::FullOutput, capture: Option<&Path>) -> bool {
        use wgpu::CurrentSurfaceTexture as Cst;
        let frame = match self.surface.get_current_texture() {
            Cst::Success(f) | Cst::Suboptimal(f) => f,
            Cst::Lost | Cst::Outdated => {
                self.surface.configure(&self.device, &self.surface_config);
                return false;
            }
            Cst::Timeout | Cst::Occluded | Cst::Validation => {
                log::debug!("surface frame unavailable; skipping");
                return false;
            }
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let pixels_per_point = full_output.pixels_per_point;
        let primitives = self
            .egui_ctx
            .tessellate(full_output.shapes, pixels_per_point);
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.surface_config.width, self.surface_config.height],
            pixels_per_point,
        };

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("egui"),
            });
        let user_buffers = self.renderer.update_buffers(
            &self.device,
            &self.queue,
            &mut encoder,
            &primitives,
            &screen,
        );
        {
            let rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("egui"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: BG.r() as f64 / 255.0,
                            g: BG.g() as f64 / 255.0,
                            b: BG.b() as f64 / 255.0,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                ..Default::default()
            });
            let mut rpass = rpass.forget_lifetime();
            self.renderer.render(&mut rpass, &primitives, &screen);
        }
        self.queue
            .submit(user_buffers.into_iter().chain([encoder.finish()]));
        if let Some(path) = capture {
            if let Err(e) = self.capture_frame(&frame.texture, path) {
                log::warn!("DLV_DEBUG_SHOT: {e}");
            }
        }
        // The next frame waits for the compositor to be ready for one, which
        // is how a hidden window is told apart (`HIDDEN_FRAME`).
        self.window.pre_present_notify();
        frame.present();
        true
    }

    /// Read the just-rendered surface texture back and write it as a PNG.
    ///
    /// Synchronous and slow by design: it exists so a milestone can be driven
    /// and inspected without an input-injection stack or an unlocked screen,
    /// and it only ever runs when `DLV_DEBUG_SHOT` is set.
    fn capture_frame(&self, texture: &wgpu::Texture, path: &Path) -> Result<(), String> {
        let (w, h) = (self.surface_config.width, self.surface_config.height);
        // `copy_texture_to_buffer` wants rows aligned to 256 bytes.
        let unpadded = w as usize * 4;
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize;
        let padded = unpadded.div_ceil(align) * align;

        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("capture"),
            size: (padded * h as usize) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("capture"),
            });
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
        self.queue.submit([encoder.finish()]);

        let slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            })
            .map_err(|e| format!("poll: {e}"))?;
        rx.recv()
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("map: {e}"))?;

        let bgra = matches!(
            self.surface_config.format,
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
        );
        let data = slice.get_mapped_range();
        let mut rgba = Vec::with_capacity(unpadded * h as usize);
        for row in 0..h as usize {
            let start = row * padded;
            for px in data[start..start + unpadded].as_chunks::<4>().0 {
                if bgra {
                    rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
                } else {
                    rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            }
        }
        drop(data);
        buffer.unmap();

        let image = image::RgbaImage::from_raw(w, h, rgba).ok_or("buffer size mismatch")?;
        image.save(path).map_err(|e| e.to_string())?;
        log::info!("DLV_DEBUG_SHOT: wrote {}", path.display());
        Ok(())
    }
}

/// Graphics init failed — fatal, and there is nothing useful to do but say so.
#[derive(Debug, thiserror::Error)]
#[error("graphics: {0}")]
pub struct GfxError(pub String);
