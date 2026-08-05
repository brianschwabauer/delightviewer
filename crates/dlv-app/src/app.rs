//! The shell: winit `ApplicationHandler` owning the render loop, egui painted
//! through egui-wgpu, repaint-on-event when idle (the shape delightvideo's
//! `dv-app/src/app.rs` settled on).
//!
//! M0's whole job here is §4.1's ordering: map the window, draw *something*
//! immediately, and swap the real image in with a short crossfade when the
//! decoder lands.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dlv_doc::Orientation;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::window::{Window, WindowId};

use crate::graphics::{Gfx, BG};
use crate::state::{Frame, Loader, Msg};

/// Fixed floating size, matched by the Hyprland windowrule (§1). Content
/// letterboxes inside it; there is deliberately no probe-then-size.
const WINDOW_SIZE: (f64, f64) = (875.0, 600.0);

/// Wayland app_id — also the class the `+floating-window` tag rule matches.
const APP_ID: &str = "delightviewer";

/// §4.1's crossfade budget. Short enough to read as "it was always there",
/// long enough that a placeholder→full-resolution swap doesn't snap.
const CROSSFADE: Duration = Duration::from_millis(80);

/// One uploaded image plus the display transform it wants.
struct Texture {
    handle: egui::TextureHandle,
    /// Source pixel size, *before* orientation.
    size: (u32, u32),
    orientation: Orientation,
}

pub struct App {
    path: PathBuf,
    loader: Loader,
    gfx: Option<Gfx>,

    /// yazi's cached preview, if it landed.
    placeholder: Option<Texture>,
    /// The real decode.
    image: Option<Texture>,
    /// Frames waiting for the first redraw (textures need an egui context).
    pending_placeholder: Option<Frame>,
    pending_image: Option<Frame>,

    /// When the real image started fading in.
    swapped_at: Option<Instant>,
    error: Option<String>,

    /// Deadline for the next scheduled repaint (repaint-on-event policy).
    repaint_at: Option<Instant>,
    /// One-shot latch so the window-map timestamp is logged exactly once.
    logged_first_frame: bool,
}

impl App {
    pub fn new(path: PathBuf, loader: Loader) -> App {
        App {
            path,
            loader,
            gfx: None,
            placeholder: None,
            image: None,
            pending_placeholder: None,
            pending_image: None,
            swapped_at: None,
            error: None,
            repaint_at: None,
            logged_first_frame: false,
        }
    }

    /// The window title is the file name — that is what a quick look is
    /// about, and it is also what shows up before any pixels do.
    fn title(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "delightviewer".to_string())
    }

    fn init_gfx(&mut self, event_loop: &ActiveEventLoop) -> Result<(), crate::graphics::GfxError> {
        use winit::platform::wayland::WindowAttributesExtWayland;

        let attrs = Window::default_attributes()
            .with_title(self.title())
            .with_inner_size(winit::dpi::LogicalSize::new(WINDOW_SIZE.0, WINDOW_SIZE.1))
            .with_name(APP_ID, APP_ID);
        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .map_err(|e| crate::graphics::GfxError(format!("create window: {e}")))?,
        );
        log::info!(
            "t+{:>6.1}ms  window-created  {}",
            crate::since_start_ms(),
            self.title()
        );
        self.gfx = Some(Gfx::new(window)?);
        Ok(())
    }

    /// Drain everything the workers have produced. Textures cannot be built
    /// here (no egui context yet on the very first pass), so frames are
    /// parked and uploaded inside the redraw.
    fn poll_workers(&mut self) -> bool {
        let mut got = false;
        while let Ok(msg) = self.loader.rx.try_recv() {
            got = true;
            match msg {
                Msg::Placeholder(f) => self.pending_placeholder = Some(f),
                Msg::Loaded(f) => self.pending_image = Some(f),
                Msg::Failed(e) => {
                    log::warn!("{}: {e}", self.path.display());
                    self.error = Some(e);
                }
            }
        }
        got
    }

    fn upload_pending(&mut self, ctx: &egui::Context) {
        if let Some(f) = self.pending_placeholder.take() {
            // A placeholder that arrives after the real image is worthless.
            if self.image.is_none() {
                self.placeholder = Some(upload(ctx, "placeholder", f));
                log::info!("t+{:>6.1}ms  placeholder-drawn", crate::since_start_ms());
            }
        }
        if let Some(f) = self.pending_image.take() {
            self.image = Some(upload(ctx, "image", f));
            self.swapped_at = Some(Instant::now());
            log::info!("t+{:>6.1}ms  real-frame-swapped", crate::since_start_ms());
        }
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop) {
        self.repaint_at = None;
        // Drain first, so the very first frame already carries whatever the
        // workers finished while wgpu was starting up (§4.1).
        self.poll_workers();
        let (raw_input, ctx) = {
            let Some(gfx) = &mut self.gfx else { return };
            (
                gfx.egui_state.take_egui_input(&gfx.window),
                gfx.egui_ctx.clone(),
            )
        };
        let mut quit = false;
        let mut fading = false;
        let title = self.title();
        // Uploads happen *inside* the frame: egui only knows the real maximum
        // texture side once the frame's raw input is installed, and it asserts
        // against it.
        let this = &mut *self;
        let mut full_output = ctx.run_ui(raw_input, |ui| {
            this.upload_pending(ui.ctx());
            if quit_pressed(ui.ctx()) {
                quit = true;
            }
            let rect = ui.max_rect();
            let painter = ui.painter().clone();
            painter.rect_filled(rect, 0.0, BG);

            let placeholder = this.placeholder.as_ref();
            let image = this.image.as_ref();
            // Crossfade progress: 1.0 immediately when there was no
            // placeholder to fade *from*.
            let fade = match (this.swapped_at, placeholder.is_some()) {
                (Some(_), false) => 1.0,
                (Some(at), true) => {
                    (at.elapsed().as_secs_f32() / CROSSFADE.as_secs_f32()).clamp(0.0, 1.0)
                }
                (None, _) => 0.0,
            };
            fading = image.is_some() && fade < 1.0;

            match (placeholder, image) {
                (Some(p), Some(i)) => {
                    draw_letterboxed(&painter, rect, p, 1.0);
                    draw_letterboxed(&painter, rect, i, fade);
                }
                (Some(p), None) => draw_letterboxed(&painter, rect, p, 1.0),
                (None, Some(i)) => draw_letterboxed(&painter, rect, i, 1.0),
                // Nothing decoded yet: the file name is the first frame (§4.1).
                (None, None) => draw_first_frame(&painter, rect, &title, this.error.as_deref()),
            }
        });
        let platform_output = std::mem::take(&mut full_output.platform_output);
        let Some(gfx) = &mut self.gfx else { return };
        gfx.egui_state
            .handle_platform_output(&gfx.window, platform_output);

        if quit {
            event_loop.exit();
            return;
        }

        let repaint_delay = full_output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|vp| vp.repaint_delay);

        if !gfx.present(full_output) {
            gfx.window.request_redraw();
            return;
        }
        if !self.logged_first_frame {
            self.logged_first_frame = true;
            log::info!("t+{:>6.1}ms  window-mapped", crate::since_start_ms());
        }

        // Repaint policy: egui says when it next needs a frame; a running
        // crossfade needs the next one immediately.
        if fading {
            gfx.window.request_redraw();
        } else if let Some(delay) = repaint_delay {
            if delay.is_zero() {
                gfx.window.request_redraw();
            } else if delay < Duration::from_secs(3600) {
                self.repaint_at = Some(Instant::now() + delay);
            }
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gfx.is_none() {
            if let Err(e) = self.init_gfx(event_loop) {
                log::error!("{e}");
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let Some(gfx) = &mut self.gfx else { return };
        let response = gfx.egui_state.on_window_event(&gfx.window, &event);
        if response.repaint {
            gfx.window.request_redraw();
        }
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                gfx.resize(size.width, size.height);
                gfx.window.request_redraw();
            }
            WindowEvent::RedrawRequested => self.redraw(event_loop),
            _ => {}
        }
    }

    /// Worker results arrive on a channel, not as winit events, so the wait
    /// has to be bounded while anything is still in flight.
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.poll_workers() {
            if let Some(gfx) = &self.gfx {
                gfx.window.request_redraw();
            }
        }
        let loading = self.image.is_none() && self.error.is_none();
        let now = Instant::now();
        match self.repaint_at {
            Some(at) if at <= now => {
                self.repaint_at = None;
                if let Some(gfx) = &self.gfx {
                    gfx.window.request_redraw();
                }
            }
            Some(at) => event_loop.set_control_flow(ControlFlow::WaitUntil(at)),
            None if loading => {
                // 2 ms is imperceptible and keeps the swap off the critical path.
                event_loop
                    .set_control_flow(ControlFlow::WaitUntil(now + Duration::from_millis(2)));
            }
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }

    /// winit's last callback, and the only point where the Wayland connection
    /// is still alive — egui-winit's clipboard worker must be joined here, not
    /// when `run_app` drops us (the same SIGSEGV-at-quit delightvideo hit).
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.placeholder = None;
        self.image = None;
        if let Some(gfx) = self.gfx.take() {
            drop(gfx.egui_state);
            drop(gfx.renderer);
            drop(gfx.surface);
            drop(gfx.queue);
            drop(gfx.device);
            drop(gfx.egui_ctx);
            drop(gfx.window);
        }
    }
}

/// M0's whole keymap (§6): the engine lands in M1.
fn quit_pressed(ctx: &egui::Context) -> bool {
    ctx.input(|i| i.key_pressed(egui::Key::Q) || i.key_pressed(egui::Key::Escape))
}

fn upload(ctx: &egui::Context, name: &str, f: Frame) -> Texture {
    // A 4000×3000 photo is bigger than plenty of GPUs' maximum texture side,
    // and egui asserts rather than fails. Fit it first; the aspect the quad is
    // drawn at still comes from the *source* size, so nothing shifts.
    let max = ctx.input(|i| i.max_texture_side).max(1) as u32;
    let shrunk = fit_within(f.width, f.height, &f.rgba, max);
    let (tw, th, pixels) = match &shrunk {
        Some((w, h, rgba)) => (*w, *h, rgba.as_slice()),
        None => (f.width, f.height, f.rgba.as_slice()),
    };
    let image = egui::ColorImage::from_rgba_unmultiplied([tw as usize, th as usize], pixels);
    Texture {
        handle: ctx.load_texture(name, image, egui::TextureOptions::LINEAR),
        size: (f.width, f.height),
        orientation: f.orientation,
    }
}

/// Nearest-neighbour downscale to fit `max` on the long side. `None` means it
/// already fits — the overwhelmingly common case, and no copy.
///
/// Nearest is a placeholder-grade resample and it shows on a heavy downscale;
/// M1's zoom work replaces this whole path with a wgpu texture the viewer
/// owns, and it can go away then.
fn fit_within(w: u32, h: u32, rgba: &[u8], max: u32) -> Option<(u32, u32, Vec<u8>)> {
    if w <= max && h <= max {
        return None;
    }
    let scale = (max as f32 / w.max(h) as f32).min(1.0);
    let (nw, nh) = (
        ((w as f32 * scale) as u32).max(1),
        ((h as f32 * scale) as u32).max(1),
    );
    let mut out = Vec::with_capacity((nw * nh * 4) as usize);
    for y in 0..nh {
        let sy = (y as u64 * h as u64 / nh as u64) as usize;
        for x in 0..nw {
            let sx = (x as u64 * w as u64 / nw as u64) as usize;
            let i = (sy * w as usize + sx) * 4;
            out.extend_from_slice(&rgba[i..i + 4]);
        }
    }
    log::debug!("image {w}x{h} exceeds the {max}px texture limit; showing {nw}x{nh}");
    Some((nw, nh, out))
}

/// The pre-decode frame: themed background plus the file name, so the window
/// is never an empty box (§4.1). An error replaces the subtitle.
fn draw_first_frame(painter: &egui::Painter, rect: egui::Rect, title: &str, error: Option<&str>) {
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        title,
        egui::FontId::proportional(15.0),
        egui::Color32::from_gray(150),
    );
    if let Some(e) = error {
        painter.text(
            rect.center() + egui::vec2(0.0, 22.0),
            egui::Align2::CENTER_CENTER,
            e,
            egui::FontId::proportional(12.0),
            egui::Color32::from_gray(105),
        );
    }
}

/// Draw `tex` fitted inside `rect`, preserving aspect and never upscaling past
/// 1:1 in source pixels… except that M0 is fit-to-window, so it *does* scale
/// up: view-only quick look shows the whole thing. Zoom arrives in M1.
fn draw_letterboxed(painter: &egui::Painter, rect: egui::Rect, tex: &Texture, alpha: f32) {
    let (dw, dh) = tex.orientation.apply_to_size(tex.size.0, tex.size.1);
    if dw == 0 || dh == 0 || rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let scale = (rect.width() / dw as f32).min(rect.height() / dh as f32);
    let size = egui::vec2(dw as f32 * scale, dh as f32 * scale);
    let fitted = egui::Rect::from_center_size(rect.center(), size);

    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    let tint = egui::Color32::from_white_alpha(a);
    let mut mesh = egui::Mesh::with_texture(tex.handle.id());
    push_oriented_quad(&mut mesh, fitted, tex.orientation, tint);
    painter.add(egui::Shape::mesh(mesh));
}

/// A textured quad whose UVs carry the EXIF transform. Rotating the *sampling*
/// rather than the pixels is why `dlv-doc` never touches the buffer (§4.2).
fn push_oriented_quad(
    mesh: &mut egui::Mesh,
    rect: egui::Rect,
    orientation: Orientation,
    color: egui::Color32,
) {
    use egui::pos2;

    // Source corners, in source order.
    let a = pos2(0.0, 0.0); // top-left
    let b = pos2(1.0, 0.0); // top-right
    let c = pos2(1.0, 1.0); // bottom-right
    let d = pos2(0.0, 1.0); // bottom-left

    // For each *display* corner (LT, RT, RB, LB), which source corner it samples.
    let uv = match orientation {
        Orientation::Normal => [a, b, c, d],
        Orientation::FlipH => [b, a, d, c],
        Orientation::Rotate180 => [c, d, a, b],
        Orientation::FlipV => [d, c, b, a],
        Orientation::Transpose => [a, d, c, b],
        Orientation::Rotate90 => [d, a, b, c],
        Orientation::Transverse => [c, b, a, d],
        Orientation::Rotate270 => [b, c, d, a],
    };

    let idx = mesh.vertices.len() as u32;
    let corners = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
    ];
    for (pos, uv) in corners.into_iter().zip(uv) {
        mesh.vertices.push(egui::epaint::Vertex { pos, uv, color });
    }
    mesh.indices
        .extend_from_slice(&[idx, idx + 1, idx + 2, idx, idx + 2, idx + 3]);
}
