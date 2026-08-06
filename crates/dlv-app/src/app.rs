//! The shell: winit `ApplicationHandler` owning the render loop, egui painted
//! through egui-wgpu, repaint-on-event when idle (the shape delightvideo's
//! `dv-app/src/app.rs` settled on).
//!
//! M0's job here was §4.1's ordering: map the window, draw *something*
//! immediately, swap the real image in with a short crossfade. M1 adds the
//! interaction core on top of that — the keymap router, the Carousel gesture
//! machine (`gesture.rs`), sibling navigation with a slide transition, and the
//! four overlays in `ui/`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dlv_doc::{Animation, DocKind, Meta, Orientation, Siblings};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::window::{Window, WindowId};

use crate::command::Command;
use crate::fileops;
use crate::gesture::{self, GestureEvent, Gestures, Vec2, View, WheelUnit};
use crate::graphics::{Gfx, BG};
use crate::keymap::{Chord, Context, Keymap, Lookup, Mods};
use crate::playback::Player;
use crate::rerender::{PageStep, VectorView};
use crate::state::{Doc, Frame, Library, Msg, PageRaster};
use crate::ui;

/// Fixed floating size, matched by the Hyprland windowrule (§1). Content
/// letterboxes inside it; there is deliberately no probe-then-size.
const WINDOW_SIZE: (f64, f64) = (875.0, 600.0);

/// Wayland app_id — also the class the `+floating-window` tag rule matches.
const APP_ID: &str = "delightviewer";

/// §4.1's crossfade budget. Short enough to read as "it was always there",
/// long enough that a placeholder→full-resolution swap doesn't snap.
const CROSSFADE: Duration = Duration::from_millis(80);

/// How long the `n / total` position indicator lingers after a navigation.
const POSITION_LINGER: Duration = Duration::from_millis(1400);

/// One uploaded image plus the display transform it wants.
///
/// `_handle` is `Some` for pixels egui owns (a decoded still, an animation
/// frame) and `None` for a texture registered with the renderer by hand — a
/// video frame converted by `video.rs`. It is never read: holding it is what
/// keeps egui's texture alive. Everything downstream draws `id`, so a video
/// frame and a JPEG are the same thing to the view transform (§6 M2).
struct Texture {
    _handle: Option<egui::TextureHandle>,
    id: egui::TextureId,
    /// Source pixel size, *before* orientation.
    size: (u32, u32),
    orientation: Orientation,
}

impl Texture {
    fn display_size(&self) -> Vec2 {
        let (w, h) = self.orientation.apply_to_size(self.size.0, self.size.1);
        Vec2::new(w as f32, h as f32)
    }
}

/// The `DLV_DEBUG_CMDS` self-test hook (§8): a comma-separated command script
/// executed one step per interval once the window is on screen, so a milestone
/// can be driven for real without an input-injection stack.
struct DebugScript {
    /// A command, plus the text a step may carry (`rename=new.png`) for the
    /// commands that open a text field.
    steps: Vec<(Command, Option<String>)>,
    next: usize,
    /// Set on the first present; the script starts from there, not from
    /// process start, so it never races the window.
    started: Option<Instant>,
    interval: Duration,
    /// `DLV_DEBUG_SHOT` prefix: one PNG of the real framebuffer per step.
    shot_prefix: Option<PathBuf>,
    /// How many shots have been written, for the file-name counter.
    shots: usize,
    /// A capture waiting for its animation to settle: when, and what to call it.
    shot_at: Option<(Instant, &'static str)>,
}

impl DebugScript {
    fn from_env() -> Option<DebugScript> {
        let raw = std::env::var("DLV_DEBUG_CMDS").ok()?;
        let shot_prefix = std::env::var_os("DLV_DEBUG_SHOT").map(PathBuf::from);
        let interval = std::env::var("DLV_DEBUG_INTERVAL_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(200);
        let mut steps = Vec::new();
        for step in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let (name, arg) = match step.split_once('=') {
                Some((n, a)) => (n.trim(), Some(a.trim().to_string())),
                None => (step, None),
            };
            // Both spellings work: the shell-friendly `zoom_in` and the
            // canonical `zoom-in` that `keymap.toml` uses.
            let canonical = name.replace('_', "-");
            match Command::from_name(&canonical) {
                Some(c) => steps.push((c, arg)),
                None => log::warn!("DLV_DEBUG_CMDS: unknown command '{name}'"),
            }
        }
        if steps.is_empty() {
            return None;
        }
        log::info!("DLV_DEBUG_CMDS: {} step(s) every {interval}ms", steps.len());
        Some(DebugScript {
            steps,
            next: 0,
            started: None,
            interval: Duration::from_millis(interval),
            shot_prefix,
            shots: 0,
            shot_at: None,
        })
    }

    /// The command due now, if any.
    fn due(&mut self, now: Instant) -> Option<(Command, Option<String>)> {
        let started = self.started?;
        if self.next >= self.steps.len() {
            return None;
        }
        let due_at = started + self.interval * (self.next as u32 + 1);
        if now < due_at {
            return None;
        }
        let (cmd, arg) = self.steps[self.next].clone();
        self.next += 1;
        log::info!("t+{:>6.1}ms  debug-cmd  {}", crate::since_start_ms(), cmd.name());
        // Capture near the end of this step's slot, so the 200–300 ms zoom and
        // slide animations the command started have settled by then.
        if self.shot_prefix.is_some() {
            self.shot_at = Some((now + self.interval.mul_f32(0.85), cmd.name()));
        }
        Some((cmd, arg))
    }

    /// The next moment the app has to be awake for: a command, or a capture.
    fn next_deadline(&self) -> Option<Instant> {
        let started = self.started?;
        let cmd = (self.next < self.steps.len())
            .then(|| started + self.interval * (self.next as u32 + 1));
        let shot = self.shot_at.map(|(at, _)| at);
        match (cmd, shot) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// The file this frame should be captured to, if any. Consumed.
    fn take_shot_path(&mut self, now: Instant) -> Option<PathBuf> {
        let prefix = self.shot_prefix.clone()?;
        // The very first frame is captured unprompted, so a script always has
        // a "before" to compare against.
        let label = match self.shot_at {
            Some((at, name)) if now >= at => {
                self.shot_at = None;
                name.to_string()
            }
            _ if self.shots == 0 && self.started.is_some() => "start".to_string(),
            _ => return None,
        };
        self.shots += 1;
        Some(PathBuf::from(format!(
            "{}-{:02}-{label}.png",
            prefix.display(),
            self.shots
        )))
    }
}

/// A looping animated still (§4.2): the decoded frames, the clock they play
/// against, and the single egui texture they take turns living in.
///
/// One texture, updated in place, not one per frame: a 200-frame animation
/// would otherwise be 200 live GPU textures for a picture that shows one of
/// them at a time.
struct AnimState {
    anim: Arc<Animation>,
    started: Instant,
    /// Which frame the texture currently holds.
    index: Option<usize>,
    texture: Option<egui::TextureHandle>,
}

impl AnimState {
    fn new(anim: Arc<Animation>) -> AnimState {
        AnimState {
            anim,
            started: Instant::now(),
            index: None,
            texture: None,
        }
    }

    /// The frame due at `now`, uploaded if it is not the one already up.
    /// `None` means nothing changed and the last texture still stands.
    fn tick(&mut self, ctx: &egui::Context, now: Instant) -> Option<Texture> {
        let elapsed = now.saturating_duration_since(self.started).as_micros() as i64;
        let want = self.anim.frame_at(elapsed);
        if self.index == Some(want) && self.texture.is_some() {
            return None;
        }
        let frame = self.anim.frames.get(want)?;
        let size = [self.anim.width as usize, self.anim.height as usize];
        let image = egui::ColorImage::from_rgba_unmultiplied(size, &frame.rgba);
        match &mut self.texture {
            Some(handle) => handle.set(image, egui::TextureOptions::LINEAR),
            None => {
                self.texture = Some(ctx.load_texture("animation", image, egui::TextureOptions::LINEAR))
            }
        }
        self.index = Some(want);
        let handle = self.texture.as_ref()?;
        Some(Texture {
            id: handle.id(),
            _handle: Some(handle.clone()),
            size: (self.anim.width, self.anim.height),
            orientation: Orientation::Normal,
        })
    }

    /// When the next frame is due — the repaint policy's deadline, so a slow
    /// animation costs slow repaints.
    fn next_deadline(&self, now: Instant) -> Instant {
        let elapsed = now.saturating_duration_since(self.started).as_micros() as i64;
        let total = self.anim.total_us().max(1);
        let mut t = elapsed.rem_euclid(total);
        let mut acc = 0i64;
        for f in &self.anim.frames {
            acc += f.delay_us;
            if t < f.delay_us {
                return now + Duration::from_micros((acc - elapsed.rem_euclid(total)).max(1) as u64);
            }
            t -= f.delay_us;
        }
        now + Duration::from_millis(16)
    }
}

pub struct App {
    siblings: Siblings,
    library: Library,
    gfx: Option<Gfx>,

    /// yazi's cached preview of the *first* file, if it landed.
    placeholder: Option<Texture>,
    /// The file currently on screen.
    image: Option<Texture>,
    /// The file being slid away from, kept alive for the slide transition.
    outgoing: Option<Texture>,
    /// Frames waiting for the next redraw (textures need an egui context).
    pending_placeholder: Option<(PathBuf, Frame)>,
    pending_doc: Option<(PathBuf, Doc)>,
    /// Finished page rasters waiting to become textures. Uploaded inside the
    /// frame, like everything else — a raster can land before there is a `Gfx`
    /// at all (§4.1: the worker starts before the window does).
    pending_pages: Vec<(PathBuf, PageRaster)>,

    /// Video/audio transport (§4.6). Built on the first temporal file and kept
    /// afterwards — the cpal device and the controller thread cost ~25 ms.
    player: Option<Player>,
    /// An animated still, looping (§4.2). No transport, by design.
    anim: Option<AnimState>,
    /// The open PDF or SVG: pages, the density debounce and the page-texture
    /// LRU (§4.4).
    vector: Option<VectorView>,

    /// When the real image started fading in.
    swapped_at: Option<Instant>,
    error: Option<String>,

    gestures: Gestures,
    keymap: Keymap,
    /// Chords typed so far in an unfinished sequence (`g` waiting for `g`).
    pending_chords: Vec<Chord>,

    info_open: bool,
    help_open: bool,
    rename: Option<ui::rename::Rename>,
    toasts: ui::toast::Toasts,
    meta: Option<Meta>,
    navigated_at: Option<Instant>,

    /// A page turn whose raster has landed and whose slide has not started yet
    /// (the slide needs the frame's `Input`, the upload does not).
    page_turned: Option<i32>,
    /// egui's device scale, cached so the re-render can size a raster in
    /// *physical* pixels outside a frame closure.
    pixels_per_point: f32,

    debug: Option<DebugScript>,
    quit: bool,

    /// Deadline for the next scheduled repaint (repaint-on-event policy).
    repaint_at: Option<Instant>,
    /// One-shot latch so the window-map timestamp is logged exactly once.
    logged_first_frame: bool,
}

impl App {
    pub fn new(path: PathBuf, library: Library) -> App {
        let siblings = Siblings::for_file(&path);
        let mut keymap = Keymap::default_bindings();
        if let Some(config) = Keymap::user_overrides_path() {
            if let Ok(text) = std::fs::read_to_string(&config) {
                for warning in keymap.apply_overrides(&text) {
                    log::warn!("{warning}");
                }
            }
        }
        App {
            siblings,
            library,
            gfx: None,
            placeholder: None,
            image: None,
            outgoing: None,
            pending_placeholder: None,
            pending_doc: None,
            pending_pages: Vec::new(),
            player: None,
            anim: None,
            vector: None,
            swapped_at: None,
            error: None,
            gestures: Gestures::new(),
            keymap,
            pending_chords: Vec::new(),
            info_open: false,
            help_open: false,
            rename: None,
            toasts: ui::toast::Toasts::new(),
            meta: None,
            navigated_at: None,
            page_turned: None,
            pixels_per_point: 1.0,
            debug: DebugScript::from_env(),
            quit: false,
            repaint_at: None,
            logged_first_frame: false,
        }
    }

    fn path(&self) -> PathBuf {
        self.siblings
            .current()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }

    /// The window title is the file name — that is what a quick look is
    /// about, and it is also what shows up before any pixels do.
    fn title(&self) -> String {
        self.path()
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "delightviewer".to_string())
    }

    /// The context stack, most specific first (§5). `Pdf` is pushed for **any**
    /// open vector document, not only a multi-page one: the page keys should
    /// mean the same thing (and say so in `?`) whether or not this particular
    /// PDF happens to have a second page. On a single-page document they are
    /// simply no-ops. `Edit` joins the stack in M4.
    fn contexts(&self) -> Vec<Context> {
        let mut out = Vec::with_capacity(3);
        if self.vector.is_some() {
            out.push(Context::Pdf);
        }
        out.push(Context::View);
        out.push(Context::Global);
        out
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
        let current = self.path();
        let (messages, got) = self.library.poll();
        for msg in messages {
            match msg {
                Msg::Placeholder(path, f) => {
                    if path == current && self.image.is_none() {
                        self.pending_placeholder = Some((path, f));
                    }
                }
                Msg::Loaded(path, doc) => {
                    if path == current {
                        self.pending_doc = Some((path, doc));
                        self.error = None;
                    }
                }
                // The waveform is cached in the Library; the redraw picks it up
                // from there, so there is nothing to do but come back awake.
                Msg::Waveform(_, _) => {}
                Msg::Page(path, raster) => {
                    if path == current {
                        self.pending_pages.push((path, raster));
                    }
                }
                // A neighbour that turned out to be temporal media: classified,
                // deliberately not decoded (§6 M2's preload policy).
                Msg::Deferred(path, kind) => {
                    log::debug!("preload skipped {kind:?} {}", path.display());
                }
                Msg::Failed(path, e) => {
                    log::warn!("{}: {e}", path.display());
                    if path == current {
                        self.error = Some(e);
                    }
                }
            }
        }
        got
    }

    fn upload_pending(&mut self, ctx: &egui::Context) {
        if let Some((_, f)) = self.pending_placeholder.take() {
            // A placeholder that arrives after the real image is worthless.
            if self.image.is_none() {
                self.placeholder = Some(upload(ctx, "placeholder", &f));
                log::info!("t+{:>6.1}ms  placeholder-drawn", crate::since_start_ms());
            }
        }
        self.upload_pending_pages();
        let Some((path, doc)) = self.pending_doc.take() else {
            return;
        };
        match doc {
            Doc::Still(f) => {
                self.image = Some(upload(ctx, "image", &f));
                self.meta = Some(Meta::read(&path, Some(f.kind), Some(f.display_size())));
            }
            Doc::Animated(anim) => {
                self.meta = Some(Meta::read(
                    &path,
                    Some(DocKind::AnimatedStill),
                    Some((anim.width, anim.height)),
                ));
                log::info!(
                    "t+{:>6.1}ms  animation  {} frames, {:.2}s loop",
                    crate::since_start_ms(),
                    anim.frames.len(),
                    anim.total_us() as f32 / 1e6
                );
                self.anim = Some(AnimState::new(anim));
            }
            Doc::Temporal(info) => {
                self.meta = Some(Meta::read(
                    &path,
                    Some(info.kind),
                    (info.width > 0).then_some((info.width, info.height)),
                ));
                self.open_temporal(&path, &info);
            }
            Doc::Vector(info) => {
                let nominal = dlv_doc::vector::nominal_size(info.page_size(0));
                self.meta = Some(Meta::read(&path, Some(info.kind), Some(nominal)));
                log::info!(
                    "t+{:>6.1}ms  vector  {} page(s), {:.0}x{:.0}pt",
                    crate::since_start_ms(),
                    info.page_count(),
                    info.page_size(0).0,
                    info.page_size(0).1
                );
                self.vector = Some(VectorView::new(path.clone(), (*info).clone()));
                // The pages themselves arrive as rasters; the crossfade starts
                // when the first one does, not now.
                return;
            }
        }
        self.swapped_at = Some(Instant::now());
        log::info!("t+{:>6.1}ms  real-frame-swapped", crate::since_start_ms());
    }

    /// Turn finished rasters into page textures (§4.4's atomic swap: the new
    /// texture is created, uploaded and registered before the outgoing one is
    /// freed, and the view only starts pointing at it on the next draw).
    fn upload_pending_pages(&mut self) {
        if self.pending_pages.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_pages);
        let (Some(view), Some(gfx)) = (&mut self.vector, &mut self.gfx) else {
            return;
        };
        let mut first = false;
        for (path, raster) in pending {
            if path != view.path {
                continue;
            }
            let had = view.first_page_drawn;
            let turned = view.accept(&gfx.device, &gfx.queue, &mut gfx.renderer, &raster);
            first |= !had && view.first_page_drawn;
            if let Some(direction) = turned {
                self.page_turned = Some(direction);
            }
        }
        if first {
            self.swapped_at = Some(Instant::now());
            log::info!("t+{:>6.1}ms  real-frame-swapped", crate::since_start_ms());
        }
    }

    /// Hand a video/audio file to the controller, building it on first use
    /// (§4.1 — cpal is not initialised until something actually plays).
    fn open_temporal(&mut self, path: &Path, info: &crate::state::TemporalInfo) {
        let now = Instant::now();
        let Some(gfx) = &self.gfx else { return };
        let player = self
            .player
            .get_or_insert_with(|| Player::new(&gfx.device, &gfx.queue, now));
        player.open(path, info, now);
    }

    // ── Navigation ─────────────────────────────────────────────────────────

    /// Move `offset` files and start the slide transition. Everything that
    /// changes the displayed file goes through here so the preload, the title
    /// and the view reset can never be forgotten.
    fn navigate(&mut self, offset: i32, now: Instant) {
        if self.siblings.len() <= 1 {
            return;
        }
        let moved = match offset.cmp(&0) {
            std::cmp::Ordering::Greater => self.siblings.step(offset as isize).is_some(),
            std::cmp::Ordering::Less => self.siblings.step(offset as isize).is_some(),
            std::cmp::Ordering::Equal => false,
        };
        if !moved {
            return;
        }
        self.after_file_change(Some(offset.signum()), now);
    }

    fn jump(&mut self, to_first: bool, now: Instant) {
        let moved = if to_first {
            self.siblings.first().is_some()
        } else {
            self.siblings.last().is_some()
        };
        if moved {
            self.after_file_change(Some(if to_first { -1 } else { 1 }), now);
        }
    }

    /// Everything that must happen when the displayed file changes.
    fn after_file_change(&mut self, direction: Option<i32>, now: Instant) {
        let viewport_width = self
            .gfx
            .as_ref()
            .map(|g| g.surface_config.width as f32)
            .unwrap_or(WINDOW_SIZE.0 as f32);
        self.outgoing = self.image.take();
        self.placeholder = None;
        self.error = None;
        self.swapped_at = None;
        self.meta = None;
        self.anim = None;
        self.pending_doc = None;
        // Same reasoning as the player below: a page texture is freed here, so
        // a PDF cannot be the thing that slides away.
        self.close_vector();
        // Leaving a video must stop its audio, not merely stop drawing it. The
        // controller itself is kept — reopening one is a `set_source`.
        if let (Some(player), Some(gfx)) = (&mut self.player, &mut self.gfx) {
            player.close(&mut gfx.renderer);
            // Closing frees the converted frame's texture, so a video cannot
            // be the thing that slides away: its pixels are already gone.
            if self.outgoing.as_ref().is_some_and(|t| t._handle.is_none()) {
                self.outgoing = None;
            }
        }
        self.navigated_at = Some(now);
        self.gestures
            .reset_for_new_item(direction, now, viewport_width);

        let path = self.path();
        // The file being shown is requested first, so the single worker's queue
        // is already a priority queue (state.rs).
        self.library.request(&path);
        if let Some(doc) = self.library.get(&path).cloned() {
            self.pending_doc = Some((path.clone(), doc));
        } else if let Some(e) = self.library.error(&path) {
            self.error = Some(e.to_string());
        }
        self.preload_neighbours();

        if let Some(gfx) = &self.gfx {
            gfx.window.set_title(&self.title());
            gfx.window.request_redraw();
        }
    }

    /// Warm the two files on either side, and drop anything further away.
    ///
    /// `preload`, not `request`: a neighbour that turns out to be a video or an
    /// audio file is classified and then left alone (§6 M2). Warming those
    /// would mean a decoder — and, for audio, a full waveform pass — running
    /// for a file nobody has asked to see, three of them at a time in a folder
    /// of clips. Stills stay eagerly warmed; that is what makes `→` instant.
    fn preload_neighbours(&mut self) {
        let keep: Vec<PathBuf> = [0isize, 1, -1]
            .iter()
            .filter_map(|&o| self.siblings.peek(o).map(Path::to_path_buf))
            .collect();
        for path in keep.iter().skip(1) {
            self.library.preload(path);
        }
        self.library.prune(&keep);
    }

    // ── Command router ─────────────────────────────────────────────────────

    fn execute(&mut self, cmd: Command, input: &gesture::Input, held: bool) {
        match cmd {
            Command::Quit => self.quit = true,
            Command::Escape => self.escape(input),
            Command::Help => self.help_open = !self.help_open,

            Command::PrevSibling => self.navigate(-1, input.now),
            Command::NextSibling => self.navigate(1, input.now),
            Command::FirstSibling => self.jump(true, input.now),
            Command::LastSibling => self.jump(false, input.now),

            Command::ZoomIn
            | Command::ZoomOut
            | Command::ZoomFit
            | Command::ZoomActual
            | Command::ZoomDouble => {
                self.gestures.command(cmd, input);
            }

            Command::ToggleInfo => self.info_open = !self.info_open,
            Command::Fullscreen => self.toggle_fullscreen(),

            Command::CopyImage => self.copy_image(),
            Command::CopyPath => self.copy_path(),
            Command::Trash => self.trash(input.now),
            Command::Rename => self.rename = Some(ui::rename::Rename::start(&self.path())),
            Command::OpenWith => {
                let result = fileops::open_with_default(&self.path());
                if result.is_error() {
                    self.toasts.notify(result.message().to_string(), true);
                }
            }
            Command::Undo => self.undo(),

            // M4 owns this; the binding exists so `Tab` is reserved and `?`
            // tells the truth about what the app will do.
            Command::ToggleEdit => self.toasts.notify("Edit mode lands in M4", false),

            // Transport (§5) — inert unless a temporal file is open, which is
            // why every arm goes through `transport`.
            Command::PlayPause
            | Command::ShuttleReverse
            | Command::ShuttleForward
            | Command::SkipBack
            | Command::SkipForward
            | Command::PrevEdge
            | Command::NextEdge
            | Command::StepBack
            | Command::StepForward
            | Command::Mute
            | Command::VolumeUp
            | Command::VolumeDown => self.transport(cmd, input.now, held),

            Command::PageUp => self.page_step(-1, input),
            Command::PageDown => self.page_step(1, input),
            Command::PageFirst => {
                let to = self.vector.as_ref().map(|v| -(v.page as i32)).unwrap_or(0);
                self.page_step(to, input);
            }
            Command::PageLast => {
                let to = self
                    .vector
                    .as_ref()
                    .map(|v| v.page_count() as i32 - 1 - v.page as i32)
                    .unwrap_or(0);
                self.page_step(to, input);
            }
        }
    }

    // ── Vector documents (§4.4) ────────────────────────────────────────────

    /// The viewport in *physical* pixels, which is what a raster is sized in.
    fn viewport_px(&self, input: &gesture::Input) -> Vec2 {
        Vec2::new(
            input.viewport.x * self.pixels_per_point,
            input.viewport.y * self.pixels_per_point,
        )
    }

    /// Turn `delta` pages. The page does **not** change until its raster
    /// exists (§4.4): the current page keeps drawing, so a page turn can be
    /// slow but is never blank.
    fn page_step(&mut self, delta: i32, input: &gesture::Input) {
        if delta == 0 {
            return;
        }
        let viewport = self.viewport_px(input);
        let scale = self.gestures.view().scale;
        let Some(view) = &mut self.vector else { return };
        let path = view.path.clone();
        match view.step_page(delta, viewport, scale) {
            PageStep::Render(key) => {
                self.library.render_page(&path, key.page, key.width, key.height);
            }
            PageStep::Switched(direction) => {
                self.gestures.start_page_slide(direction, input, input.now);
            }
            PageStep::None | PageStep::Waiting => {}
        }
    }

    /// One frame of the re-render pipeline: start the page-turn slide a landed
    /// raster earned, run the debounce, and point the view at the current page.
    fn tick_vector(&mut self, input: &gesture::Input) {
        if self.vector.is_none() {
            self.gestures.set_pages(None);
            return;
        }
        if let Some(direction) = self.page_turned.take() {
            self.gestures.start_page_slide(direction, input, input.now);
        }
        let viewport = self.viewport_px(input);
        let scale = self.gestures.view().scale;
        let (request, texture, pages) = {
            let Some(view) = &mut self.vector else { return };
            (
                view.tick(viewport, scale, input.now)
                    .map(|key| (view.path.clone(), key)),
                view.texture(),
                (view.page, view.page_count()),
            )
        };
        if let Some((path, key)) = request {
            self.library.render_page(&path, key.page, key.width, key.height);
        }
        if let Some(tex) = texture {
            self.image = Some(Texture {
                _handle: None,
                id: tex.id,
                size: tex.size,
                orientation: tex.orientation,
            });
        }
        self.gestures.set_pages(Some(pages));
    }

    /// Free every page texture and forget the document — before the renderer
    /// goes, and before anything still holding one of those ids draws again.
    fn close_vector(&mut self) {
        let Some(mut view) = self.vector.take() else {
            return;
        };
        if let Some(gfx) = &mut self.gfx {
            view.clear(&mut gfx.renderer);
        }
        self.pending_pages.clear();
        self.page_turned = None;
        // The id `image` (and any outgoing slide) is holding has just been
        // freed — the same trap `after_file_change` avoids for video frames.
        if self.image.as_ref().is_some_and(|t| t._handle.is_none()) {
            self.image = None;
        }
        if self.outgoing.as_ref().is_some_and(|t| t._handle.is_none()) {
            self.outgoing = None;
        }
    }

    /// The transport keys (§5, §7.3's ladder). Nothing here has any effect
    /// unless the controller has a file open: an animated still deliberately
    /// has no transport, and a photograph has nothing to play.
    fn transport(&mut self, cmd: Command, now: Instant, held: bool) {
        let Some(player) = self.player.as_mut().filter(|p| p.kind().is_some()) else {
            return;
        };
        match cmd {
            Command::PlayPause => player.play_pause(now),
            Command::ShuttleReverse => player.shuttle(-1.0, held, now),
            Command::ShuttleForward => player.shuttle(1.0, held, now),
            Command::SkipBack => player.skip(-crate::playback::SKIP_US, now),
            Command::SkipForward => player.skip(crate::playback::SKIP_US, now),
            Command::PrevEdge => player.seek_edge(false, now),
            Command::NextEdge => player.seek_edge(true, now),
            Command::StepBack => player.step(-1, now),
            Command::StepForward => player.step(1, now),
            Command::Mute => {
                let muted = player.toggle_mute(now);
                self.toasts
                    .notify(if muted { "Muted" } else { "Unmuted" }.to_string(), false);
            }
            Command::VolumeUp | Command::VolumeDown => {
                let step = if cmd == Command::VolumeUp {
                    crate::playback::VOLUME_STEP
                } else {
                    -crate::playback::VOLUME_STEP
                };
                let v = player.nudge_volume(step, now);
                self.toasts
                    .notify(format!("Volume {}%", (v * 100.0).round() as i32), false);
            }
            _ => {}
        }
    }

    /// §5's layered Esc: whatever is most "on top" goes away first, and only a
    /// plain view quits.
    fn escape(&mut self, input: &gesture::Input) {
        if self.rename.take().is_some() {
            return;
        }
        if self.help_open {
            self.help_open = false;
            return;
        }
        if self.toasts.is_showing() {
            self.toasts.clear();
            return;
        }
        if self.gestures.is_zoomed() {
            self.gestures.command(Command::ZoomFit, input);
            return;
        }
        if self.info_open {
            self.info_open = false;
            return;
        }
        self.quit = true;
    }

    fn toggle_fullscreen(&mut self) {
        let Some(gfx) = &self.gfx else { return };
        let now_full = gfx.window.fullscreen().is_some();
        gfx.window.set_fullscreen(if now_full {
            None
        } else {
            Some(winit::window::Fullscreen::Borderless(None))
        });
    }

    /// `y` — image data for stills, the path for everything else (§5).
    fn copy_image(&mut self) {
        let path = self.path();
        let Some(frame) = self.library.still(&path).cloned() else {
            // Nothing decoded (a video, a PDF, a failed decode): the path is
            // the useful thing to have on the clipboard.
            self.copy_path();
            return;
        };
        match fileops::encode_png(
            frame.width,
            frame.height,
            &frame.rgba,
            frame.orientation,
        ) {
            Ok(png) => {
                let result = fileops::copy_image_png(&png);
                self.toasts
                    .notify(result.message().to_string(), result.is_error());
            }
            Err(e) => self.toasts.notify(format!("Copy failed: {e}"), true),
        }
    }

    fn copy_path(&mut self) {
        let path = self.path();
        let text = path.to_string_lossy().into_owned();
        let result = fileops::copy_text(&text);
        let message = if result.is_error() {
            result.message().to_string()
        } else {
            "Copied path".to_string()
        };
        self.toasts.notify(message, result.is_error());
    }

    fn trash(&mut self, now: Instant) {
        let path = self.path();
        match fileops::trash(&path) {
            Ok(trashed) => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.library.forget(&path);
                let remaining = self.siblings.remove_current().is_some();
                if remaining {
                    self.after_file_change(None, now);
                } else {
                    // The folder is empty now; there is nothing left to look at.
                    self.quit = true;
                }
                self.toasts.notify_undoable(
                    format!("Trashed {name}"),
                    ui::toast::Undoable::Trash(trashed),
                );
            }
            Err(e) => {
                // Also logged, not just toasted: `gio trash` refuses tmpfs and
                // other "system internal" mounts, and a headless run has no
                // toast to read.
                log::warn!("trash {}: {e}", path.display());
                self.toasts.notify(format!("Trash failed: {e}"), true);
            }
        }
    }

    fn undo(&mut self) {
        let Some(undoable) = self.toasts.take_undo() else {
            return;
        };
        match undoable {
            ui::toast::Undoable::Trash(t) => match fileops::untrash(&t) {
                Ok(()) => {
                    self.siblings.insert(&t.original);
                    self.after_file_change(None, Instant::now());
                    self.toasts.notify("Restored", false);
                }
                Err(e) => {
                    log::warn!("restore {}: {e}", t.original.display());
                    self.toasts.notify(format!("Restore failed: {e}"), true);
                }
            },
        }
    }

    fn commit_rename(&mut self, new_name: String) {
        // The path the field was opened on, not the current one: a background
        // event must not be able to redirect a rename someone already typed.
        let Some(path) = self.rename.as_ref().map(|r| r.original.clone()) else {
            return;
        };
        match fileops::rename(&path, &new_name) {
            Ok(target) => {
                self.rename = None;
                self.library.forget(&path);
                self.siblings.rebind(&target);
                self.after_file_change(None, Instant::now());
                self.toasts.notify(format!("Renamed to {new_name}"), false);
            }
            Err(e) => {
                if let Some(r) = &mut self.rename {
                    r.error = Some(e);
                }
            }
        }
    }

    // ── Input ──────────────────────────────────────────────────────────────

    /// Read egui's input into the gesture layer's own shape (§4.3 builds on
    /// egui's input layer, not on raw winit).
    fn gather_input(&self, ctx: &egui::Context, area: egui::Rect) -> gesture::Input {
        let content = self
            .image
            .as_ref()
            .map(Texture::display_size)
            // A vector document knows its shape before it has any pixels, and
            // the gesture layer wants the real page aspect from the first frame
            // — not the placeholder's, and not 1×1.
            .or_else(|| {
                self.vector
                    .as_ref()
                    .map(|v| {
                        let (w, h) = v.nominal();
                        Vec2::new(w as f32, h as f32)
                    })
            })
            .or_else(|| self.placeholder.as_ref().map(Texture::display_size))
            .unwrap_or(Vec2::new(1.0, 1.0));
        let centre = area.center();
        ctx.input(|i| {
            let mut wheel = Vec::new();
            for event in &i.events {
                if let egui::Event::MouseWheel {
                    unit,
                    delta,
                    modifiers,
                    ..
                } = event
                {
                    let unit = match unit {
                        egui::MouseWheelUnit::Point => WheelUnit::Point,
                        egui::MouseWheelUnit::Line => WheelUnit::Line,
                        egui::MouseWheelUnit::Page => WheelUnit::Page,
                    };
                    wheel.push((unit, Vec2::new(delta.x, delta.y), modifiers.command));
                }
            }
            gesture::Input {
                viewport: Vec2::new(area.width(), area.height()),
                content,
                pointer: i
                    .pointer
                    .latest_pos()
                    .map(|p| Vec2::new(p.x - centre.x, p.y - centre.y)),
                pointer_down: i.pointer.primary_down(),
                pointer_pressed: i.pointer.primary_pressed(),
                pointer_released: i.pointer.primary_released(),
                pointer_delta: Vec2::new(i.pointer.delta().x, i.pointer.delta().y),
                // egui reports points per second; the Carousel's momentum
                // constant is in points per millisecond.
                velocity: Vec2::new(
                    i.pointer.velocity().x / 1000.0,
                    i.pointer.velocity().y / 1000.0,
                ),
                ctrl: i.modifiers.command,
                wheel,
                zoom_delta: i.zoom_delta(),
                now: Instant::now(),
            }
        })
    }

    /// Turn key presses into commands through the keymap (§5). Returns the
    /// commands to run, in order.
    fn route_keys(&mut self, ctx: &egui::Context) -> Vec<(Command, bool)> {
        let mut out = Vec::new();
        // While the rename field is up the keymap is bypassed entirely, so
        // typing a file name cannot trash the file it names.
        if self.rename.is_some() {
            return out;
        }
        // The repeat flag rides along: it is what paces a *held* `j`/`l` up the
        // shuttle ladder instead of letting key repeat rocket it to 128×.
        let presses: Vec<(Chord, bool)> = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Key {
                        key,
                        pressed: true,
                        repeat,
                        modifiers,
                        ..
                    } => Some((
                        Chord {
                            mods: Mods::from_egui(*modifiers),
                            key: *key,
                        },
                        *repeat,
                    )),
                    _ => None,
                })
                .collect()
        });
        let contexts = self.contexts();
        for (chord, held) in presses {
            match self.keymap.lookup(&contexts, &self.pending_chords, chord) {
                Lookup::Match(cmd) => {
                    self.pending_chords.clear();
                    out.push((cmd, held));
                }
                Lookup::Prefix => self.pending_chords.push(chord),
                Lookup::None => {
                    // An unbound key ends any sequence in progress — `g x` must
                    // not leave `g` armed for the next keystroke.
                    self.pending_chords.clear();
                }
            }
        }
        out
    }

    // ── Frame ──────────────────────────────────────────────────────────────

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

        let mut full_output = ctx.run_ui(raw_input, |ui| self.frame(ui));

        let platform_output = std::mem::take(&mut full_output.platform_output);
        let Some(gfx) = &mut self.gfx else { return };
        gfx.egui_state
            .handle_platform_output(&gfx.window, platform_output);

        if self.quit {
            event_loop.exit();
            return;
        }

        let repaint_delay = full_output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|vp| vp.repaint_delay);
        let now = Instant::now();
        let animating = self.is_animating(now);
        let shot = self.debug.as_mut().and_then(|d| d.take_shot_path(now));
        let debug_deadline = self.debug.as_ref().and_then(DebugScript::next_deadline);
        let Some(gfx) = &mut self.gfx else { return };

        if !gfx.present(full_output, shot.as_deref()) {
            gfx.window.request_redraw();
            return;
        }
        if !self.logged_first_frame {
            self.logged_first_frame = true;
            log::info!("t+{:>6.1}ms  window-mapped", crate::since_start_ms());
            if let Some(d) = &mut self.debug {
                d.started = Some(Instant::now());
            }
        }

        // Repaint policy: egui says when it next needs a frame; anything the
        // app is animating needs the next one immediately.
        if animating {
            gfx.window.request_redraw();
        } else {
            let mut next: Option<Instant> = None;
            if let Some(delay) = repaint_delay {
                if delay.is_zero() {
                    gfx.window.request_redraw();
                    return;
                }
                if delay < Duration::from_secs(3600) {
                    next = Some(now + delay);
                }
            }
            if let Some(deadline) = debug_deadline {
                next = Some(next.map_or(deadline, |n| n.min(deadline)));
            }
            // A frame the controller was asked for but has not published yet:
            // it lands in a few milliseconds and there is no event to carry it.
            if self
                .player
                .as_ref()
                .is_some_and(crate::playback::Player::awaiting_frame)
            {
                let deadline = now + Duration::from_millis(4);
                next = Some(next.map_or(deadline, |n| n.min(deadline)));
            }
            // A looping animation wakes up for its next frame and not before:
            // a 10 fps gif has no business asking for 60 repaints a second.
            if let Some(deadline) = self.anim.as_ref().map(|a| a.next_deadline(now)) {
                next = Some(next.map_or(deadline, |n| n.min(deadline)));
            }
            // §4.4's 220 ms re-render debounce: one more link in the same
            // chain, exactly as M2's handoff note anticipated.
            if let Some(deadline) = self.vector.as_ref().and_then(VectorView::deadline) {
                next = Some(next.map_or(deadline, |n| n.min(deadline)));
            }
            self.repaint_at = next;
        }
    }

    fn is_animating(&self, now: Instant) -> bool {
        let fading = self.image.is_some()
            && self
                .swapped_at
                .map(|at| now.duration_since(at) < CROSSFADE)
                .unwrap_or(false);
        let playing = self.player.as_ref().is_some_and(Player::is_playing);
        let strip_awake = self
            .player
            .as_ref()
            .filter(|p| p.kind().is_some())
            .is_some_and(|p| now < p.strip_deadline());
        fading
            || playing
            || strip_awake
            || self.gestures.is_animating(now)
            || self.toasts.next_repaint(now).is_some()
            || self
                .navigated_at
                .map(|at| now.duration_since(at) < POSITION_LINGER)
                .unwrap_or(false)
    }

    /// One egui frame: uploads, input, commands, then everything that draws.
    ///
    /// Uploads happen *inside* the frame because egui only knows the real
    /// maximum texture side once the frame's raw input is installed, and it
    /// asserts against it (M0 progress log).
    fn frame(&mut self, ui: &mut egui::Ui) {
        self.pixels_per_point = ui.ctx().pixels_per_point();
        self.upload_pending(ui.ctx());
        let area = ui.max_rect();
        let painter = ui.painter().clone();
        painter.rect_filled(area, 0, BG);

        let input = self.gather_input(ui.ctx(), area);

        // Gestures first: a drag that lands this frame should be reflected in
        // what this frame draws, not in the next one.
        let mut commands: Vec<(Command, bool)> = Vec::new();
        self.media_pointer(area, &input);
        if self.rename.is_none() && !self.help_open && !self.is_audio_view() {
            for event in self.gestures.update(&input) {
                match event {
                    GestureEvent::Navigate(offset) => self.navigate(offset, input.now),
                    GestureEvent::Dismiss => self.quit = true,
                    GestureEvent::PageStep(delta) => self.page_step(delta, &input),
                }
            }
        }
        // A zoomed image advertises that it can be dragged, and says so harder
        // while it is being dragged.
        ui.ctx().set_cursor_icon(match self.gestures.phase() {
            gesture::Phase::PanX | gesture::Phase::PinchZoom | gesture::Phase::PanYDismiss => {
                egui::CursorIcon::Grabbing
            }
            _ if self.gestures.is_zoomed() => egui::CursorIcon::Grab,
            _ => egui::CursorIcon::Default,
        });

        commands.extend(self.route_keys(ui.ctx()));
        let scripted = self.debug.as_mut().and_then(|d| d.due(input.now));
        if let Some((cmd, _)) = &scripted {
            commands.push((*cmd, false));
        }
        // A click on the toast's Undo button is the same command the `u` key is.
        if input.pointer_released {
            if let Some(pos) = ui.ctx().input(|i| i.pointer.interact_pos()) {
                if self.toasts.undo_hit(pos) {
                    commands.push((Command::Undo, false));
                }
            }
        }
        for (cmd, held) in commands {
            self.execute(cmd, &input, held);
            if self.quit {
                return;
            }
        }
        // A scripted `rename=new.png` fills the field it just opened and
        // commits — the one command whose effect needs typing, and the reason
        // a script step may carry a value at all (§8).
        if let (Some((Command::Rename, Some(name))), true) = (&scripted, self.rename.is_some()) {
            let name = name.clone();
            self.commit_rename(name);
        }

        self.tick_media(ui.ctx(), input.now);
        self.tick_vector(&input);
        self.draw_content(&painter, area, input.now);
        self.draw_overlays(ui, area, input.now);
    }

    // ── Temporal media ─────────────────────────────────────────────────────

    fn is_audio_view(&self) -> bool {
        self.player
            .as_ref()
            .is_some_and(|p| p.kind() == Some(DocKind::Audio))
    }

    /// Does the transport strip belong on screen at all? Video and Audio only
    /// — an animated still gets no controls, by design (§1).
    fn has_transport(&self) -> bool {
        self.player.as_ref().is_some_and(|p| p.kind().is_some())
    }

    /// Pointer work that belongs to the transport: keeping the strip awake,
    /// and the click/drag seek on the waveform and the position bar.
    fn media_pointer(&mut self, area: egui::Rect, input: &gesture::Input) {
        if !self.has_transport() {
            return;
        }
        let moved = input.pointer_delta.x.abs() + input.pointer_delta.y.abs() > 0.1;
        let Some(player) = self.player.as_mut() else {
            return;
        };
        if moved || input.pointer_down || input.pointer_pressed {
            player.note_activity(input.now);
        }
        if !input.pointer_down && !input.pointer_pressed {
            return;
        }
        // The pointer arrives centred on the viewport (gesture space); the
        // seek targets are in screen points.
        let Some(p) = input.pointer else { return };
        let pos = area.center() + egui::vec2(p.x, p.y);
        let audio = player.kind() == Some(DocKind::Audio);
        let strip = ui::transport::rect(area).expand2(egui::vec2(0.0, 8.0));
        if strip.contains(pos) {
            let f = ((pos.x - strip.left()) / strip.width().max(1.0)).clamp(0.0, 1.0);
            player.seek_fraction(f, input.now);
        } else if audio {
            if let Some(f) = ui::waveform::seek_fraction(area, pos) {
                player.seek_fraction(f, input.now);
            }
        }
    }

    /// Advance whatever is moving — the looping animation's frame, and the
    /// controller's newest decoded frame — into `self.image`, which is what
    /// the view transform draws. A video frame and a JPEG are the same thing
    /// by the time they get there (`video.rs`).
    fn tick_media(&mut self, ctx: &egui::Context, now: Instant) {
        if let Some(anim) = &mut self.anim {
            if let Some(tex) = anim.tick(ctx, now) {
                self.image = Some(tex);
            }
        }
        let Some(gfx) = &mut self.gfx else { return };
        let Some(player) = &mut self.player else { return };
        if let Some(frame) = player.frame(&gfx.device, &gfx.queue, &mut gfx.renderer) {
            self.image = Some(Texture {
                _handle: None,
                id: frame.id,
                size: (frame.width, frame.height),
                // A video frame carries no EXIF; rotation metadata in a
                // container is M5's problem, not the viewer's.
                orientation: Orientation::Normal,
            });
        }
    }

    fn draw_content(&mut self, painter: &egui::Painter, area: egui::Rect, now: Instant) {
        let view = self.gestures.view();
        let x = self.gestures.handoff_offset(now);
        // The page turn and the dismiss drop share the vertical axis; a drag is
        // committed to one or the other, so they are never both live.
        let dismiss = self.gestures.dismiss_offset() + self.gestures.page_offset(now);

        // The outgoing file leaves in the opposite direction from one viewport
        // away, so the pair reads as one strip sliding past.
        if let (Some(out), Some(slide)) = (&self.outgoing, self.gestures.slide()) {
            let p = slide.progress(now);
            let out_x = x - slide.direction * area.width();
            draw_item(painter, area, out, View::FIT, out_x, 0.0, 1.0 - p * 0.15);
            let _ = p;
        } else if self.outgoing.is_some() {
            self.outgoing = None;
        }

        let fade = match (self.swapped_at, self.placeholder.is_some()) {
            (Some(_), false) => 1.0,
            (Some(at), true) => {
                (now.duration_since(at).as_secs_f32() / CROSSFADE.as_secs_f32()).clamp(0.0, 1.0)
            }
            (None, _) => 0.0,
        };

        match (self.placeholder.as_ref(), self.image.as_ref()) {
            (Some(p), Some(i)) => {
                draw_item(painter, area, p, view, x, dismiss, 1.0);
                draw_item(painter, area, i, view, x, dismiss, fade);
            }
            (Some(p), None) => draw_item(painter, area, p, view, x, dismiss, 1.0),
            (None, Some(i)) => draw_item(painter, area, i, view, x, dismiss, 1.0),
            // An audio file's picture is its waveform (§4.6).
            (None, None) if self.is_audio_view() => {
                let path = self.path();
                match self.library.waveform(&path) {
                    Some(w) => {
                        let progress = self
                            .player
                            .as_ref()
                            .map(|p| ui::transport::progress(&p.state()))
                            .unwrap_or(0.0);
                        ui::waveform::draw(painter, area, w, progress);
                    }
                    None => ui::waveform::draw_pending(painter, area),
                }
            }
            // A vector document whose shape is known but whose first page has
            // not been rasterized yet: a blank page, letterboxed exactly where
            // the real one will land. It is on screen within a frame of the
            // open, and the page does not move when the pixels arrive (§6 M3).
            (None, None) if self.vector.is_some() => {
                if let Some(v) = &self.vector {
                    let (w, h) = v.nominal();
                    draw_blank_page(painter, area, Vec2::new(w as f32, h as f32), view, x, dismiss);
                }
            }
            // Nothing decoded yet: the file name is the first frame (§4.1).
            (None, None) => {
                draw_first_frame(painter, area, &self.title(), self.error.as_deref());
            }
        }

        if let Some(player) = &self.player {
            if player.kind().is_some() {
                ui::transport::draw(painter, area, &player.state(), player.strip_alpha(now));
            }
        }
    }

    fn draw_overlays(&mut self, ui: &mut egui::Ui, area: egui::Rect, now: Instant) {
        let painter = ui.painter().clone();

        if self.info_open {
            let meta = self.meta.get_or_insert_with(|| {
                Meta::read(
                    self.siblings.current().unwrap_or(Path::new("")),
                    None,
                    None,
                )
            });
            ui::info::draw(&painter, area, meta);
        }

        // The position indicator fades out after a navigation, and stays up
        // while the info panel is open (where it is part of the answer).
        let alpha = if self.info_open {
            1.0
        } else {
            match self.navigated_at {
                Some(at) => {
                    let age = now.duration_since(at).as_secs_f32();
                    let life = POSITION_LINGER.as_secs_f32();
                    (1.0 - (age / life)).clamp(0.0, 1.0)
                }
                None => 0.0,
            }
        };
        ui::info::draw_position(
            &painter,
            area,
            self.siblings.index(),
            self.siblings.len(),
            alpha,
        );
        if let Some(v) = &self.vector {
            ui::info::draw_page_position(&painter, area, v.page, v.page_count());
        }

        self.toasts.draw(&painter, area, now);

        if self.help_open {
            ui::help::draw(&painter, area, &self.keymap);
        }

        if let Some(rename) = &mut self.rename {
            ui::rename::Rename::draw_scrim(&painter, area);
            match rename.draw(ui, area) {
                ui::rename::RenameOutcome::Pending => {}
                ui::rename::RenameOutcome::Cancelled => self.rename = None,
                ui::rename::RenameOutcome::Commit(name) => self.commit_rename(name),
            }
        }
    }
}

impl ApplicationHandler<crate::Wake> for App {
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

    /// A worker finished something. M1 discovered these by polling every 2 ms
    /// while a decode was in flight; M2 replaced that with this wakeup, so an
    /// idle viewer really is idle and a playing one is paced by its own frames.
    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: crate::Wake) {
        if self.poll_workers() {
            if let Some(gfx) = &self.gfx {
                gfx.window.request_redraw();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.poll_workers() {
            if let Some(gfx) = &self.gfx {
                gfx.window.request_redraw();
            }
        }
        let now = Instant::now();
        match self.repaint_at {
            Some(at) if at <= now => {
                self.repaint_at = None;
                if let Some(gfx) = &self.gfx {
                    gfx.window.request_redraw();
                }
            }
            Some(at) => event_loop.set_control_flow(ControlFlow::WaitUntil(at)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }

    /// winit's last callback, and the only point where the Wayland connection
    /// is still alive — egui-winit's clipboard worker must be joined here, not
    /// when `run_app` drops us (the same SIGSEGV-at-quit delightvideo hit).
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // The controller thread and the cpal stream must go before the device
        // they were built from.
        if let Some(mut player) = self.player.take() {
            if let Some(gfx) = &mut self.gfx {
                player.close(&mut gfx.renderer);
            }
            player.shutdown();
        }
        self.anim = None;
        self.close_vector();
        self.placeholder = None;
        self.image = None;
        self.outgoing = None;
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

fn upload(ctx: &egui::Context, name: &str, f: &Frame) -> Texture {
    // Most GPUs allow 8192–16384 px a side, so a 4000×3000 photo goes up at
    // full resolution and zoom is a bilinear magnify of real pixels. Anything
    // past the device limit still has to be resampled, and M1 replaced M0's
    // nearest-neighbour stand-in with a proper filtered downscale — a heavy
    // shrink is where nearest is at its ugliest.
    let max = ctx.input(|i| i.max_texture_side).max(1) as u32;
    let shrunk = fit_within(f.width, f.height, &f.rgba, max);
    let (tw, th, pixels) = match &shrunk {
        Some(img) => (img.width(), img.height(), img.as_raw().as_slice()),
        None => (f.width, f.height, f.rgba.as_slice()),
    };
    let image = egui::ColorImage::from_rgba_unmultiplied([tw as usize, th as usize], pixels);
    let handle = ctx.load_texture(name, image, egui::TextureOptions::LINEAR);
    Texture {
        id: handle.id(),
        _handle: Some(handle),
        size: (f.width, f.height),
        orientation: f.orientation,
    }
}

/// Filtered downscale to fit `max` on the long side. `None` means it already
/// fits — the overwhelmingly common case, and no copy.
///
/// Catmull-Rom rather than the M0 nearest-neighbour stand-in: this path only
/// runs on images larger than the GPU's maximum texture side, which means the
/// shrink is severe, which is precisely where point sampling aliases into
/// glitter. It costs tens of milliseconds on an image that big, once.
fn fit_within(w: u32, h: u32, rgba: &[u8], max: u32) -> Option<image::RgbaImage> {
    if w <= max && h <= max {
        return None;
    }
    let src = image::RgbaImage::from_raw(w, h, rgba.to_vec())?;
    let scale = (max as f32 / w.max(h) as f32).min(1.0);
    let (nw, nh) = (
        ((w as f32 * scale) as u32).max(1),
        ((h as f32 * scale) as u32).max(1),
    );
    log::debug!("image {w}x{h} exceeds the {max}px texture limit; showing {nw}x{nh}");
    Some(image::imageops::resize(
        &src,
        nw,
        nh,
        image::imageops::FilterType::CatmullRom,
    ))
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

/// The page-shaped rectangle a vector document shows before its first raster
/// exists. Same fit, same transform, same place as the real page.
fn draw_blank_page(
    painter: &egui::Painter,
    rect: egui::Rect,
    content: Vec2,
    view: View,
    x_offset: f32,
    y_offset: f32,
) {
    let fitted = gesture::fit_size(content, Vec2::new(rect.width(), rect.height()));
    let size = egui::vec2(fitted.x * view.scale, fitted.y * view.scale);
    let centre = rect.center() + egui::vec2(view.pan.x + x_offset, view.pan.y + y_offset);
    painter.with_clip_rect(rect).rect_filled(
        egui::Rect::from_center_size(centre, size),
        0,
        egui::Color32::from_gray(236),
    );
}

/// Draw `tex` under the view transform: fitted inside `rect`, scaled about the
/// centre, then panned. `x_offset` is the slide/handoff translation and
/// `y_offset` the dismiss drop, both in screen points.
fn draw_item(
    painter: &egui::Painter,
    rect: egui::Rect,
    tex: &Texture,
    view: View,
    x_offset: f32,
    y_offset: f32,
    alpha: f32,
) {
    let display = tex.display_size();
    if display.x <= 0.0 || rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let fitted = gesture::fit_size(display, Vec2::new(rect.width(), rect.height()));
    let size = egui::vec2(fitted.x * view.scale, fitted.y * view.scale);
    let centre = rect.center()
        + egui::vec2(view.pan.x + x_offset, view.pan.y + y_offset);
    let placed = egui::Rect::from_center_size(centre, size);

    // Nothing outside the window needs tessellating — during a slide, half of
    // what is drawn is off screen by construction.
    if !placed.intersects(rect) {
        return;
    }

    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    let tint = egui::Color32::from_white_alpha(a);
    let mut mesh = egui::Mesh::with_texture(tex.id);
    push_oriented_quad(&mut mesh, placed, tex.orientation, tint);
    // Clip to the window so a zoomed or sliding image cannot paint over the
    // overlays' margins.
    painter.with_clip_rect(rect).add(egui::Shape::mesh(mesh));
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
