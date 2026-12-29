//! Offscreen screenshots (a dev tool, test-only): the real [`App::frame`] on a
//! headless wgpu device, fed a script of keys, commands and pointer steps, its
//! frames read back and written as PNGs. A way to look at the UI without a
//! window, so it never touches the desktop somebody is working at.
//! delightfile's `snapshot.rs` (itself cut down from delightvideo's), with
//! the grade preview's GPU pass running on the same headless device.
//!
//! Everything the app draws through the GPU reaches the headless device
//! through `App::gpu` and `App::surface_size`: a video's frames, a PDF's
//! pages, a model's render. A video or audio file plays muted (the player is
//! `silenced`), and no MPRIS service is started, since there is no window.
//!
//! ```text
//! T=~/.cache/scratch/dlv-snap
//! mkdir -p $T/tmp && TMPDIR=$T/tmp XDG_STATE_HOME=$T/state XDG_DATA_HOME=$T/data \
//!   XDG_CONFIG_HOME=$T/config XDG_CACHE_HOME=$T/cache \
//!   DLV_SNAPSHOT_FILE='/path/to/picture.cr2' DLV_SNAPSHOT_SCRIPT=$T/s.txt \
//!   DLV_SNAPSHOT_DIR=$T/shots \
//!   cargo test -p dlv-app snapshot -- --ignored --nocapture
//! ```
//!
//! `DLV_SNAPSHOT_FILES`, one path a line, opens those files the way the
//! command line opens several (the first shown, the arrows walking the rest
//! in that order) and takes the place of `DLV_SNAPSHOT_FILE`.
//!
//! The `XDG_*` folders keep the run off the real ones: the edit store, the
//! copied look and the panel's `layout.json` all live under them, so a script
//! starts from nothing and leaves nothing behind. Keep `XDG_DATA_HOME` between
//! two runs to see kept edits come back. Leave `XDG_CONFIG_HOME` out to run
//! with your own `keymap.toml`.
//!
//! Script lines (points, not pixels; `#` starts a comment):
//!
//! - `size W H` — the window, in points (default 1280 × 800) · `scale F` —
//!   pixels per point (default 2) · `frames N` · `wait MS` (frames while
//!   waiting, so workers deliver and motion settles)
//! - `settle [MS]` — frames until the picture is up and nothing is being
//!   worked on in the background, at most `MS` (default 120 000). The
//!   picture is a still, a video's frame, a model's render or a page's
//!   raster; for an audio file it is the waveform, and the sleeve when the
//!   file has one. The background is a RAW's develop, the histogram, the
//!   preview bake, a video frame asked for, a page raster asked for and a
//!   save still being written
//! - `open PATH` — another file, as the chooser opens one
//! - `move X Y` · `press X Y` · `release X Y` · `click X Y` · `dclick X Y` ·
//!   `rclick X Y` · `drag X1 Y1 X2 Y2 [left|middle|right]` (a model orbits
//!   on a middle drag; a left one swipes to the next file) · `wheel DY` ·
//!   `leave` (the pointer off the window)
//! - `key CHORD` — pressed and let go, in the keymap's own spelling
//!   (`ctrl+shift+c`, `G`, `down`, `pagedown`, `space`) · `down CHORD` /
//!   `up CHORD` — held, and let go of · `type TEXT` — typed, a character at
//!   a time, spaces included
//! - `cmd NAME` — a command by its keymap name (`grade-panel`, `tool-crop`,
//!   `play-pause`, `page-down`)
//! - `shot NAME` — write `NAME.png`
//! - `replace PATH` — overwrite the open file with `PATH`'s bytes, as another
//!   program saving over it would · `copyin PATH` — copy `PATH` into the open
//!   file's folder under its own name. Both change the disk under the viewer,
//!   which notices on its next polls (`app/watch.rs`): `wait` a second or two,
//!   then `settle`
//!
//! A chord egui-winit would have read as the clipboard's (`Ctrl`+`c`, `v`,
//! `x`) arrives the way a window delivers it: the clipboard event, and the
//! key `App::window_event` puts back beside it (`clipboard_key`).

use std::path::{Path, PathBuf};

use egui::{Event, Modifiers, PointerButton, Pos2, RawInput, Rect};
use egui_wgpu::wgpu;

use super::*;

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// A device with no window: the app draws its grade preview through it
/// (`App::gpu`), and the driver renders egui's frame with the same renderer,
/// so a texture the preview registered is one this frame can show.
pub struct Gpu {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub renderer: egui_wgpu::Renderer,
    /// The driver's context, for what the app measures outside a frame
    /// (`App::egui_ctx`).
    pub ctx: egui::Context,
    /// The frame's size in pixels, which a window's surface would have
    /// (`App::surface_size`): what a model is rendered at.
    pub size: [u32; 2],
}

impl Gpu {
    fn new(ctx: egui::Context) -> Gpu {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::default(),
            compatible_surface: None,
            force_fallback_adapter: false,
        }))
        .expect("a GPU adapter");
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .expect("a GPU device");
        let renderer =
            egui_wgpu::Renderer::new(&device, FORMAT, egui_wgpu::RendererOptions::default());
        Gpu {
            device,
            queue,
            renderer,
            ctx,
            size: [1, 1],
        }
    }
}

struct Driver {
    ctx: egui::Context,
    app: App,
    size: egui::Vec2,
    ppp: f32,
    started: Instant,
    pointer: Option<Pos2>,
    modifiers: Modifiers,
    events: Vec<Event>,
    out: PathBuf,
}

impl Driver {
    fn new(mut app: App, out: PathBuf) -> Driver {
        let ctx = egui::Context::default();
        let gpu = Gpu::new(ctx.clone());
        // As `Gfx::new` and `init_gfx` do: the workers fit their textures to
        // what this device can hold.
        let max = gpu.device.limits().max_texture_dimension_2d;
        app.library.set_max_texture_side(max);
        app.headless = Some(gpu);
        Driver {
            ctx,
            app,
            size: egui::Vec2::new(1280.0, 800.0),
            ppp: 2.0,
            started: Instant::now(),
            pointer: None,
            modifiers: Modifiers::NONE,
            events: Vec::new(),
            out,
        }
    }

    fn max_side(&self) -> usize {
        self.app.headless.as_ref().map_or(2048, |g| {
            g.device.limits().max_texture_dimension_2d as usize
        })
    }

    /// The frame's size in pixels.
    fn pixels(&self) -> [u32; 2] {
        [
            (self.size.x * self.ppp).round() as u32,
            (self.size.y * self.ppp).round() as u32,
        ]
    }

    /// One frame, as `App::redraw` runs it: the workers drained first.
    fn frame(&mut self, save: Option<&str>) {
        let pixels = self.pixels();
        if let Some(gpu) = &mut self.app.headless {
            gpu.size = pixels;
        }
        self.app.poll_workers();
        // As `about_to_wait` does, between the workers and the frame.
        self.app.tick_watch(Instant::now());
        let raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
            time: Some(self.started.elapsed().as_secs_f64()),
            focused: true,
            max_texture_side: Some(self.max_side()),
            modifiers: self.modifiers,
            events: std::mem::take(&mut self.events),
            ..Default::default()
        };
        self.ctx.set_pixels_per_point(self.ppp);
        let app = &mut self.app;
        let mut out = self.ctx.run_ui(raw, |ui| app.frame(ui));
        self.app.pixels_per_point = out.pixels_per_point;
        // The commands the frame asked of the platform, which a window would
        // carry out: only the clipboard's matter here, and they are dropped.
        out.platform_output = Default::default();
        self.render(out, save);
    }

    fn frames(&mut self, n: usize) {
        for _ in 0..n {
            self.frame(None);
        }
    }

    fn wait(&mut self, ms: u64) {
        let until = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < until {
            self.frame(None);
            std::thread::sleep(Duration::from_millis(16));
        }
    }

    /// Is anything still on its way: the picture (a video's frame, a page's
    /// raster, a model's render), an audio file's waveform and sleeve, a
    /// RAW's develop, a histogram, a preview bake?
    fn busy(&self) -> bool {
        let a = &self.app;
        // An audio file has no picture: its view is the waveform, and the
        // sleeve above it when the file has one.
        let shown = match a.is_audio_view() {
            true => {
                a.library.waveform(&a.path()).is_some() && (!a.has_cover_art() || a.cover.is_some())
            }
            false => a.image.is_some(),
        };
        (a.has_file() && !shown)
            || a.player.as_ref().is_some_and(Player::awaiting_frame)
            || a.vector.as_ref().is_some_and(VectorView::rendering)
            || a.developing.is_some()
            || a.pending_develop.is_some()
            || a.histogram.busy()
            || a.pending_bake.is_some()
            || a.saver.as_ref().is_some_and(Saver::is_busy)
            || a.reloading.is_some()
    }

    fn settle(&mut self, ms: u64) {
        let until = Instant::now() + Duration::from_millis(ms);
        let mut quiet = 0;
        while Instant::now() < until && quiet < 8 {
            self.frame(None);
            quiet = if self.busy() { 0 } else { quiet + 1 };
            std::thread::sleep(Duration::from_millis(16));
        }
        if quiet < 8 {
            println!("settle: still busy after {ms} ms");
        }
    }

    fn pointer_to(&mut self, p: Pos2) {
        self.pointer = Some(p);
        self.events.push(Event::PointerMoved(p));
    }

    fn button(&mut self, button: PointerButton, pressed: bool) {
        let pos = self.pointer.unwrap_or(Pos2::ZERO);
        self.events.push(Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: self.modifiers,
        });
    }

    fn click(&mut self, p: Pos2, button: PointerButton, times: usize) {
        self.pointer_to(p);
        self.frames(1);
        for _ in 0..times {
            self.button(button, true);
            self.frames(1);
            self.button(button, false);
            self.frames(1);
        }
        self.frames(2);
    }

    fn drag(&mut self, from: Pos2, to: Pos2, button: PointerButton) {
        self.pointer_to(from);
        self.frames(1);
        self.button(button, true);
        self.frames(1);
        const STEPS: usize = 12;
        for i in 1..=STEPS {
            let t = i as f32 / STEPS as f32;
            self.pointer_to(from + (to - from) * t);
            self.frames(1);
        }
        self.button(button, false);
        self.frames(2);
    }

    fn modifiers_of(chord: Chord) -> Modifiers {
        Modifiers {
            alt: chord.mods.alt,
            ctrl: chord.mods.ctrl,
            shift: chord.mods.shift,
            mac_cmd: false,
            command: chord.mods.ctrl,
        }
    }

    /// The events a window delivers for `chord` going down.
    fn key_down(&mut self, chord: Chord, text: Option<String>) {
        let modifiers = Self::modifiers_of(chord);
        self.modifiers = modifiers;
        // What egui-winit makes of the clipboard chords, then the key the
        // window hands back beside it (`App::window_event`).
        if let Some(name) = clipboard_letter(chord.key) {
            let logical = winit::keyboard::Key::Character(
                if chord.mods.shift {
                    name.to_ascii_uppercase()
                } else {
                    name.to_string()
                }
                .into(),
            );
            let physical = winit::keyboard::PhysicalKey::Code(match chord.key {
                egui::Key::C => winit::keyboard::KeyCode::KeyC,
                egui::Key::V => winit::keyboard::KeyCode::KeyV,
                _ => winit::keyboard::KeyCode::KeyX,
            });
            if modifiers.command {
                self.events.push(match chord.key {
                    egui::Key::C => Event::Copy,
                    egui::Key::X => Event::Cut,
                    _ => Event::Paste("text".to_string()),
                });
                if let Some(e) = clipboard_key(&logical, physical, modifiers) {
                    self.events.push(e);
                }
                return;
            }
        }
        self.events.push(Event::Key {
            key: chord.key,
            physical_key: Some(chord.key),
            pressed: true,
            repeat: false,
            modifiers,
        });
        if let Some(text) = text.filter(|_| !modifiers.command) {
            self.events.push(Event::Text(text));
        }
    }

    fn key_up(&mut self, chord: Chord) {
        self.events.push(Event::Key {
            key: chord.key,
            physical_key: Some(chord.key),
            pressed: false,
            repeat: false,
            modifiers: Self::modifiers_of(chord),
        });
        self.modifiers = Modifiers::NONE;
    }

    /// Render the frame; with `save`, read it back and write a PNG.
    fn render(&mut self, out: egui::FullOutput, save: Option<&str>) {
        let ppp = out.pixels_per_point;
        let [w, h] = [
            (self.size.x * ppp).round() as u32,
            (self.size.y * ppp).round() as u32,
        ];
        let primitives = self.ctx.tessellate(out.shapes, ppp);
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [w, h],
            pixels_per_point: ppp,
        };
        let Some(gpu) = self.app.headless.as_mut() else {
            return;
        };
        for (id, delta) in &out.textures_delta.set {
            gpu.renderer
                .update_texture(&gpu.device, &gpu.queue, *id, delta);
        }
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("snapshot"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let user = gpu.renderer.update_buffers(
            &gpu.device,
            &gpu.queue,
            &mut encoder,
            &primitives,
            &screen,
        );
        {
            // The window's clear is black; `App::frame` paints `BG` over it.
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("snapshot"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                })
                .forget_lifetime();
            gpu.renderer.render(&mut pass, &primitives, &screen);
        }
        for id in &out.textures_delta.free {
            gpu.renderer.free_texture(id);
        }
        let Some(name) = save else {
            gpu.queue.submit(user.into_iter().chain([encoder.finish()]));
            return;
        };
        let row = (w * 4).div_ceil(256) * 256;
        let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("snapshot-read"),
            size: u64::from(row * h),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        gpu.queue.submit(user.into_iter().chain([encoder.finish()]));
        let slice = buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, |r| r.expect("map the readback"));
        gpu.device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("readback");
        let data = slice.get_mapped_range();
        let mut pixels = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            let line = &data[(y * row) as usize..(y * row + w * 4) as usize];
            // Opaque: the window has no see-through parts to show.
            for px in line.as_chunks::<4>().0 {
                pixels.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        drop(data);
        buffer.unmap();
        let image = image::RgbaImage::from_raw(w, h, pixels).expect("a whole frame");
        let path = self.out.join(format!("{name}.png"));
        image.save(&path).expect("write the shot");
        println!("shot {}", path.display());
    }

    fn run(&mut self, script: &str) {
        for (number, line) in script.lines().enumerate() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let (verb, rest) = line.split_once(' ').unwrap_or((line, ""));
            let rest = rest.trim();
            let nums: Vec<f32> = rest
                .split_whitespace()
                .filter_map(|n| n.parse().ok())
                .collect();
            let num = |i: usize| {
                *nums
                    .get(i)
                    .unwrap_or_else(|| panic!("line {}: `{line}` wants a number", number + 1))
            };
            let at = || Pos2::new(num(0), num(1));
            let chord = || {
                let seq = crate::keymap::parse_sequence(rest)
                    .unwrap_or_else(|e| panic!("line {}: `{rest}`: {e}", number + 1));
                seq[0]
            };
            match verb {
                "size" => self.size = egui::Vec2::new(num(0), num(1)),
                "scale" => self.ppp = num(0),
                "frames" => self.frames(num(0) as usize),
                "wait" => self.wait(num(0) as u64),
                "settle" => self.settle(nums.first().map_or(120_000, |n| *n as u64)),
                "open" => {
                    self.app.open_path(PathBuf::from(rest), Instant::now());
                    self.frames(2);
                }
                "move" => {
                    self.pointer_to(at());
                    self.frames(2);
                }
                "press" => {
                    self.pointer_to(at());
                    self.frames(1);
                    self.button(PointerButton::Primary, true);
                    self.frames(2);
                }
                "release" => {
                    self.pointer_to(at());
                    self.button(PointerButton::Primary, false);
                    self.frames(2);
                }
                "click" => self.click(at(), PointerButton::Primary, 1),
                "dclick" => self.click(at(), PointerButton::Primary, 2),
                "rclick" => self.click(at(), PointerButton::Secondary, 1),
                "drag" => {
                    let button = match rest.split_whitespace().nth(4) {
                        None | Some("left") => PointerButton::Primary,
                        Some("middle") => PointerButton::Middle,
                        Some("right") => PointerButton::Secondary,
                        Some(other) => panic!("line {}: no button `{other}`", number + 1),
                    };
                    self.drag(at(), Pos2::new(num(2), num(3)), button);
                }
                "leave" => {
                    self.pointer = None;
                    self.events.push(Event::PointerGone);
                    self.frames(2);
                }
                "wheel" => {
                    self.events.push(Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::Vec2::new(0.0, num(0)),
                        modifiers: Modifiers::NONE,
                        phase: egui::TouchPhase::Move,
                    });
                    self.frames(2);
                }
                "key" => {
                    let c = chord();
                    self.key_down(c, printable(rest));
                    self.frames(1);
                    self.key_up(c);
                    self.frames(1);
                }
                "down" => {
                    let c = chord();
                    self.key_down(c, printable(rest));
                    self.frames(2);
                }
                "up" => {
                    let c = chord();
                    self.key_up(c);
                    self.frames(2);
                }
                "type" => {
                    for ch in rest.chars() {
                        // The keymap spells the space bar out.
                        let spelling = match ch {
                            ' ' => "space".to_string(),
                            _ => ch.to_string(),
                        };
                        let c = crate::keymap::parse_sequence(&spelling)
                            .ok()
                            .map(|s| s[0])
                            .unwrap_or_else(|| panic!("line {}: no key types {ch:?}", number + 1));
                        self.key_down(c, Some(ch.to_string()));
                        self.frames(1);
                        self.key_up(c);
                        self.frames(1);
                    }
                }
                "cmd" => {
                    let command = Command::from_name(rest)
                        .unwrap_or_else(|| panic!("line {}: no command `{rest}`", number + 1));
                    // Through the debug script's own step, which `App::frame`
                    // runs where it runs the keys' commands.
                    self.app.debug = Some(DebugScript {
                        steps: vec![Step::Cmd(command, None)],
                        next: 0,
                        started: Some(Instant::now() - Duration::from_secs(1)),
                        interval: Duration::ZERO,
                        shot_prefix: None,
                        shots: 0,
                        shot_at: None,
                    });
                    self.frames(2);
                    self.app.debug = None;
                }
                "replace" => {
                    let to = self.app.path();
                    std::fs::copy(rest, &to)
                        .unwrap_or_else(|e| panic!("line {}: replace: {e}", number + 1));
                    self.frames(2);
                }
                "copyin" => {
                    let from = Path::new(rest);
                    let dir = self.app.path().parent().map(Path::to_path_buf);
                    let (Some(dir), Some(name)) = (dir, from.file_name()) else {
                        panic!("line {}: copyin: no folder or no name", number + 1);
                    };
                    std::fs::copy(from, dir.join(name))
                        .unwrap_or_else(|e| panic!("line {}: copyin: {e}", number + 1));
                    self.frames(2);
                }
                "shot" => {
                    // Two frames first, so a press this line made has painted.
                    self.frames(2);
                    self.frame(Some(rest));
                }
                other => panic!("line {}: unknown step `{other}`", number + 1),
            }
        }
    }
}

/// The text a one-character chord types, as a window would send it.
fn printable(spelling: &str) -> Option<String> {
    let mut chars = spelling.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if !c.is_whitespace() => Some(c.to_string()),
        _ if spelling == "space" => Some(" ".to_string()),
        _ => None,
    }
}

/// The letter of one of the three clipboard chords.
fn clipboard_letter(key: egui::Key) -> Option<&'static str> {
    match key {
        egui::Key::C => Some("c"),
        egui::Key::V => Some("v"),
        egui::Key::X => Some("x"),
        _ => None,
    }
}

fn env_path(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("{name} is not set")))
}

#[test]
#[ignore = "a dev tool: writes screenshots; see the module's docs"]
fn snapshot() {
    let out = env_path("DLV_SNAPSHOT_DIR");
    let script = std::fs::read_to_string(env_path("DLV_SNAPSHOT_SCRIPT")).expect("read the script");
    std::fs::create_dir_all(&out).expect("make the shots folder");
    let canonical = |file: &Path| file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    // Several files, as the command line names them: one path a line.
    let named: Option<Vec<PathBuf>> = std::env::var("DLV_SNAPSHOT_FILES").ok().map(|list| {
        list.lines()
            .filter(|line| !line.is_empty())
            .map(|line| canonical(Path::new(line)))
            .collect()
    });
    let file = match &named {
        Some(files) => files
            .first()
            .cloned()
            .expect("DLV_SNAPSHOT_FILES names a file"),
        None => canonical(&env_path("DLV_SNAPSHOT_FILE")),
    };
    let library = Library::start(Some(&file), named);
    let launch = LaunchOptions {
        edit: false,
        info: false,
        autoplay: false,
        screenshot: None,
    };
    let mut app = App::new(Some(file), library, launch);
    // The run's own `XDG_DATA_HOME`, as the window would use it.
    app.store_at = dlv_doc::store::Store::user();
    let mut driver = Driver::new(app, out);
    driver.frames(3);
    driver.run(&script);
    // The player's threads and every texture the renderer holds before the
    // device they were made on, as `exiting` does.
    let app = &mut driver.app;
    if let Some(mut player) = app.player.take() {
        if let Some((_, _, renderer)) = app.gpu() {
            player.close(renderer);
        }
        player.shutdown();
    }
    app.close_vector();
    app.close_model();
    app.close_grade();
    app.grade_preview = None;
}
