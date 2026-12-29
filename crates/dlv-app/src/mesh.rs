//! Drawing a 3D model (§6 M11): one wgpu pipeline for the mesh, one for the
//! build plate, an orbit camera, and a depth buffer.
//!
//! **It renders offscreen, exactly like a video frame does.** `video.rs`
//! explains the choice at length and it applies here word for word: everything
//! in `app.rs` that puts something on screen — the crossfade, the slide, the
//! letterbox, the annotation mapping, the `DLV_DEBUG_SHOT` capture — is
//! arithmetic on an `egui::Mesh`'s quad, and a paint callback would have to be
//! taught all of it a second time. So the mesh is rendered into an RGBA target
//! the size of the viewport, that target is registered with egui, and from
//! there a model **is a picture** as far as the rest of the app is concerned.
//!
//! That is also what makes the export work. §6 M11 accepts one export that is
//! not baked from source pixels, because a mesh has no source pixels: the same
//! pass runs at 1×, 2× or 4× the window into a target with `COPY_SRC`, is read
//! back, and is handed to `dlv_doc::save`'s ordinary still bake with the
//! annotations scaled to match. The picture on screen and the picture in the
//! file come out of the same forty lines.
//!
//! **The shading is in the shader and nowhere else** (§6 M11: no lighting rig,
//! no texture asset). A hemisphere term off the view-space normal's up
//! component, one soft key light, and a rim that brightens the silhouette —
//! which is what a matcap is a photograph of, computed rather than sampled.
//!
//! M14 added two things and neither of them changed that sentence. A **G-code
//! toolpath** (§6 M14) is drawn by a third pipeline that is the plate's own —
//! `LineList`, a point and a scalar per vertex — because a toolpath *is* a list
//! of line segments and the alternative (extruding every one of them into a
//! camera-facing quad) would be rebuilding a million-vertex buffer on every
//! frame of an orbit to draw the same lines. The one difference from the plate
//! is that the scalar is a color rather than a brightness, since a layer's
//! place in the print is what the ramp is *of*.
//!
//! The **section plane** (§6 M14) is one `discard` in the two fragment shaders
//! that draw the object. An open cut with no cap polygon, which §6 settles: the
//! inside of a part is what the two-sided shading already draws, so a slice
//! shows the walls and the infill exactly as they are rather than a lie about a
//! solid.

use std::path::PathBuf;
use std::sync::Arc;

use egui_wgpu::wgpu;

use dlv_doc::model::{Mesh, Scene};

/// The model on screen: the mesh, the camera looking at it, and the pipeline
/// that draws it. The 3D counterpart of `rerender::VectorView` — one open
/// document, owned for as long as it is what the window is showing.
pub struct ModelView {
    pub path: PathBuf,
    pub scene: Arc<Scene>,
    pub orbit: Orbit,
    /// The section plane (§6 M14), or nothing cut at all.
    pub section: Section,
    /// **The print transport** (the review's third item) — `Some` on a G-code
    /// toolpath and `None` on a mesh, which has no order to play. It lives here
    /// rather than beside the video player because it is a property of *this
    /// open file*: it opens with the toolpath and it closes with it.
    pub print: Option<crate::print::PrintTransport>,
    /// The camera `Tab` froze (§6 M11). Edit mode annotates a **shot**: the
    /// marks are in screen space, so the shot has to hold still or they would
    /// be pointing at whatever swung under them.
    pub frozen: Option<Orbit>,
    /// The pixel size the view was last rendered at — which is the coordinate
    /// space the annotations are stored in, and the 1× of the export ladder.
    pub size: (u32, u32),
    /// Where a **scripted** drag (§8's `drag=`) last was. A synthetic pointer
    /// carries absolute positions and no delta, and the orbit is a delta — so
    /// the one thing a script needs that a hand does not is somewhere to
    /// remember the last position.
    pub drag_from: Option<egui::Pos2>,
    /// The scene's own extent, measured at open (see [`ModelView::bounds`]).
    bounds: ([f32; 3], [f32; 3]),
    renderer: ModelRenderer,
}

impl ModelView {
    pub fn new(
        device: &wgpu::Device,
        path: PathBuf,
        scene: Arc<Scene>,
        aspect: f32,
        now: std::time::Instant,
    ) -> ModelView {
        let mut renderer = ModelRenderer::new(device);
        renderer.upload(device, &scene);
        let orbit = Orbit::fit(&scene, aspect);
        let bounds = scene.bounds().unwrap_or(([0.0; 3], [10.0; 3]));
        let print = crate::print::PrintTransport::new(scene.clone(), now);
        ModelView {
            path,
            scene,
            orbit,
            section: Section::default(),
            print,
            frozen: None,
            size: (1, 1),
            drag_from: None,
            bounds,
            renderer,
        }
    }

    /// The bounds the section plane is measured across, **measured once**.
    ///
    /// It is asked for on every frame — the section plane's uniform is computed
    /// from it — and answering it walks every vertex of the scene, which on a
    /// 300 000-segment toolpath is a millisecond of every frame of an orbit and
    /// four on a Benchy-class one. The scene behind a `ModelView` never
    /// changes: a new file is a new view.
    pub fn bounds(&self) -> ([f32; 3], [f32; 3]) {
        self.bounds
    }

    /// `w` (§6 M14): x → y → z → off, one key doing the toggle *and* the axis
    /// cycle, because "which way is it cut" and "is it cut" are the same
    /// question asked one press apart. Returns what the toast says.
    pub fn cycle_section(&mut self, device: &wgpu::Device) -> String {
        self.section.cycle();
        self.rebuild_section(device);
        self.section_label()
    }

    /// `Space` on a model: solid → wireframe → both → solid. Returns what the
    /// toast says, or `None` on a toolpath, which is already nothing but lines
    /// and has no surface to take away.
    pub fn cycle_wireframe(&mut self, device: &wgpu::Device) -> Option<String> {
        if matches!(self.scene.as_ref(), Scene::Path(_)) {
            return None;
        }
        let mode = self.renderer.wire().next();
        self.renderer.set_wire(device, &self.scene, mode);
        Some(mode.label().to_string())
    }

    /// How the model is being drawn — what the turntable's plan copies, so an
    /// export is a picture of what is on screen.
    pub fn wire(&self) -> Wire {
        self.renderer.wire()
    }

    /// `W` (2026-08-08, decided with Brian): **the same plane, in the same
    /// place, with the other half kept.**
    ///
    /// Not a second cycling ladder of six directions — you would press it five
    /// times to look back the way you came. With no plane up it starts one, on
    /// the first axis, flipped, so the key is never a key that does nothing.
    pub fn flip_section(&mut self, device: &wgpu::Device) -> String {
        self.section.flip();
        self.rebuild_section(device);
        self.section_label()
    }

    /// What the toast says about the cut as it stands.
    fn section_label(&self) -> String {
        let Some(axis) = self.section.axis else {
            return "Section off".to_string();
        };
        // **The sign names the half that is kept**, which is the half you can
        // see — `−X` is everything below the plane and is what a cut has always
        // been here, `+X` is everything above it. A sign rather than the word
        // "flipped", because "flipped" is a fact about the last key pressed and
        // this is a fact about the picture.
        let sign = if self.section.flipped { "+" } else { "−" };
        format!(
            "Section: {sign}{}",
            match axis {
                Axis::X => "X",
                Axis::Y => "Y",
                Axis::Z => "Z",
            }
        )
    }

    /// `Ctrl`-drag while a section is up: slide the plane along its own normal,
    /// **following the pointer**.
    ///
    /// `dx`/`dy` are the frame's drag in points, `dy` positive downwards.
    ///
    /// M14 shipped this as `t -= dy / height` — the vertical drag alone, with a
    /// sign — and Brian's hands found it inverted. It could not be anything
    /// else: the plane's normal is a direction *in the scene*, and where that
    /// direction points *on the screen* depends on the camera. At the opening
    /// three-quarter view the model's +x runs right and slightly **down** the
    /// window, so dragging up moved an x-plane the way you would expect a
    /// z-plane to move; +y runs right and up, and only +z is honestly vertical.
    /// One of three axes agreed with the old rule and the other two did not,
    /// from one camera angle, and a spin of the model changed which.
    ///
    /// So the plane is moved by [`Orbit::screen_normal`]: project the normal
    /// into the window, take the drag's component along that projected
    /// direction, and convert it back to millimeters at the target's depth
    /// through the same arithmetic [`Orbit::pan_by`] uses. The plane then sits
    /// under the pointer from **any** camera angle and on any of the three axes,
    /// with no sign anywhere in it.
    ///
    /// The rate is a consequence rather than a constant, and it is the right
    /// one: a fitted 6 mm bushing and a fitted 300 mm bracket are the same
    /// number of pixels across, so the same drag still crosses either — but
    /// dollying in now slides the plane more slowly, because the pointer is
    /// what it is following.
    pub fn drag_section(&mut self, device: &wgpu::Device, dx: f32, dy: f32, viewport_height: f32) {
        let Some(axis) = self.section.axis else {
            return;
        };
        let (lo, hi) = self.bounds();
        let a = axis.index();
        let span = (hi[a] - lo[a]).max(0.001);
        let camera = self.camera();
        let Some((dir, foreshorten)) = camera.screen_normal(axis) else {
            // The normal is pointing straight at the camera: it has no
            // direction on the screen at all, so there is no drag that could
            // mean "along it". Refusing is the honest answer — the alternative
            // is a plane that leaps on a gesture whose direction is undefined.
            return;
        };
        let along = dx * dir.0 + dy * dir.1;
        let mm_per_point = camera.mm_per_point(viewport_height);
        let before = self.section.t;
        self.section.t =
            (self.section.t + along * mm_per_point / (foreshorten * span)).clamp(0.0, 1.0);
        if self.section.t != before {
            self.rebuild_section(device);
        }
    }

    /// Put the plane at an exact fraction of the part — what §8's `section=`
    /// step drives, and the one place the drag's destination is named rather
    /// than accumulated.
    pub fn set_section_t(&mut self, device: &wgpu::Device, t: f32) {
        if self.section.axis.is_none() {
            return;
        }
        self.section.t = t.clamp(0.0, 1.0);
        self.rebuild_section(device);
    }

    /// Is the plane up? The pointer asks, before it decides whose drag this is.
    pub fn has_section(&self) -> bool {
        self.section.axis.is_some()
    }

    fn rebuild_section(&mut self, device: &wgpu::Device) {
        let bounds = self.bounds();
        self.renderer.upload_section(device, bounds, self.section);
    }

    /// The camera to draw with: the frozen one while edit mode has it.
    pub fn camera(&self) -> Orbit {
        self.frozen.unwrap_or(self.orbit)
    }

    /// Is the camera being held still by edit mode?
    pub fn is_frozen(&self) -> bool {
        self.frozen.is_some()
    }

    /// Freeze at the current view, or thaw — `Tab`, in both directions. Thawing
    /// puts the camera back where the freeze found it, so a session that was
    /// annotated and left does not also move the model.
    pub fn set_frozen(&mut self, frozen: bool) {
        match (frozen, self.frozen) {
            (true, None) => self.frozen = Some(self.orbit),
            (false, Some(orbit)) => {
                self.orbit = orbit;
                self.frozen = None;
            }
            _ => {}
        }
    }

    /// **What of the toolpath is on screen**, or `None` for all of it — which
    /// is a mesh, and a `.gcode` nobody has scrubbed.
    pub fn reveal(&self) -> Option<Reveal> {
        let print = self.print.as_ref()?;
        if !print.revealing() {
            return None;
        }
        let Scene::Path(toolpath) = self.scene.as_ref() else {
            return None;
        };
        let (complete, fraction) = print.at();
        Some(Reveal::of(toolpath, complete, fraction))
    }

    /// Draw the current camera into the on-screen target.
    pub fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        renderer: &mut egui_wgpu::Renderer,
        width: u32,
        height: u32,
    ) -> Option<ViewTex> {
        let camera = self.camera();
        let reveal = self.reveal();
        self.size = (width.max(1), height.max(1));
        self.renderer.render(
            device,
            queue,
            renderer,
            &camera,
            self.plane(),
            reveal.as_ref(),
            width,
            height,
        )
    }

    /// The export pass (§6 M11): the same camera at `scale` times the window,
    /// read back as tightly packed RGBA.
    pub fn render_scaled(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        scale: u32,
    ) -> Result<(u32, u32, Vec<u8>), String> {
        let scale = scale.clamp(1, 8);
        let (w, h) = (self.size.0 * scale, self.size.1 * scale);
        // The export photographs **what is on screen**, mid-reveal included: a
        // picture of a print half-drawn is a thing somebody would want, and an
        // export that quietly drew the rest of it would not be the shot they
        // composed. Same rule the frozen camera follows.
        let reveal = self.reveal();
        let rgba = self.renderer.render_to_rgba(
            device,
            queue,
            &self.camera(),
            self.plane(),
            reveal.as_ref(),
            w,
            h,
        )?;
        Ok((w, h, rgba))
    }

    /// The plane in the form the shader takes it: a normal and an offset, and
    /// a zero normal for "nothing is cut".
    pub fn plane(&self) -> [f32; 4] {
        self.section.plane(self.bounds())
    }

    /// The same file read again: the camera stays exactly where `old` had it
    /// (angles, distance and target), and `0` frames the new scene.
    pub fn keep_camera(&mut self, old: &ModelView) {
        let fit = self.orbit;
        self.orbit = Orbit {
            fit_distance: fit.fit_distance,
            fit_target: fit.fit_target,
            ..old.orbit
        };
        self.frozen = old.frozen;
        // Already at this window's size, so the first render does not refit.
        self.size = old.size;
    }

    /// Re-frame for a new window shape without moving the camera's angles.
    pub fn refit(&mut self, aspect: f32) {
        let scene = self.scene.clone();
        self.orbit.refit(&scene, aspect);
        if let Some(frozen) = &mut self.frozen {
            frozen.refit(&scene, aspect);
        }
    }

    /// Free the registered texture — the same invalidation `close_vector` and
    /// `close_grade` do, and for the same reason.
    pub fn close(&mut self, renderer: &mut egui_wgpu::Renderer) {
        self.renderer.clear(renderer);
    }
}

/// Which way a section plane faces (§6 M14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Axis {
    X,
    Y,
    Z,
}

impl Axis {
    fn index(self) -> usize {
        match self {
            Axis::X => 0,
            Axis::Y => 1,
            Axis::Z => 2,
        }
    }
}

/// **The section plane** (§6 M14): a cut through the model, along one axis,
/// positioned as a fraction of the part's own bounding box.
///
/// A fraction rather than a millimeter, because the plane belongs to the *part*
/// — the same drag has to cross a 6 mm bushing and a 300 mm bracket in one
/// gesture, and a plane parked at "42 mm" would be outside half the models the
/// viewer opens.
///
/// **The cut is open** (§6 M14, settled): everything on the far side of the
/// plane is discarded and nothing is drawn in its place, so what you see is the
/// object's own inside — walls, infill, the two-sided shading doing its job. A
/// cap polygon would mean solving the cross-section of an arbitrary mesh, and
/// §6 records it as a Future idea rather than a missing piece.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Section {
    pub axis: Option<Axis>,
    /// Where along the axis, 0 at the low face of the bounding box and 1 at the
    /// high one.
    pub t: f32,
    /// **Which half is kept** — `W` (2026-08-08, decided with Brian). False is
    /// the low side, which is what a cut has always been here; true keeps the
    /// high side of the *same plane at the same place*.
    ///
    /// A sign beside the axis rather than a second ladder of six axes: "which
    /// way is it cut" and "which half am I looking at" are two questions, and a
    /// key that answered both by cycling would make you press it five times to
    /// undo one glance. [`Section::t`] stays a fraction along the axis whichever
    /// half is kept, so the drag's arithmetic never learns about this at all.
    pub flipped: bool,
}

impl Section {
    /// The plane as the shader takes it: `[nx, ny, nz, offset]`, keeping
    /// everything with `dot(n, p) <= offset`. A **zero normal means no cut**,
    /// which is one branch in the shader rather than a second uniform.
    ///
    /// A flip is the whole vector negated — `dot(-n, p) <= -offset` is
    /// `dot(n, p) >= offset`, the other half of the identical plane — so the
    /// shader has nothing to learn either. The normal stays unit length, which
    /// is what its "is anything cut at all" test reads.
    pub fn plane(&self, bounds: ([f32; 3], [f32; 3])) -> [f32; 4] {
        let Some(position) = self.position(bounds) else {
            return [0.0; 4];
        };
        let axis = self.axis.expect("a positioned section has an axis");
        let sign = if self.flipped { -1.0 } else { 1.0 };
        let mut n = [0.0f32; 4];
        n[axis.index()] = sign;
        n[3] = sign * position;
        n
    }

    /// `w`: x → y → z → off. The whole of the key except the upload, so the
    /// transitions can be walked without a GPU.
    pub fn cycle(&mut self) {
        self.axis = match self.axis {
            None => Some(Axis::X),
            Some(Axis::X) => Some(Axis::Y),
            Some(Axis::Y) => Some(Axis::Z),
            Some(Axis::Z) => None,
        };
        // A fresh cut always starts through the middle of the part, which is
        // the one position that shows something on every model.
        self.t = 0.5;
        // **Walking the axes keeps the side; putting the plane away forgets
        // it** (2026-08-08, recorded). While a cut is up, which half you are
        // looking from is a preference about *this look at this part* and
        // survives a change of axis — otherwise `w` would silently undo the
        // `W` you just pressed. `w` to *off* ends the look, so the next cut
        // starts on the default side at the default place, exactly as `t` does.
        if self.axis.is_none() {
            self.flipped = false;
        }
    }

    /// `W`: the same plane, in the same place, with the other half kept — and
    /// from nothing, a cut on the first axis already flipped, so the key is
    /// never a key that does nothing.
    pub fn flip(&mut self) {
        if self.axis.is_none() {
            self.axis = Some(Axis::X);
            self.t = 0.5;
        }
        self.flipped = !self.flipped;
    }

    /// **Where the plane is**, in the scene's own millimeters along its axis —
    /// which is the one thing about a section a flip does not change, and is
    /// therefore what the outline is drawn at.
    ///
    /// A hair past the box at either end, so t = 0 and t = 1 are "all of it"
    /// and "none of it" exactly rather than nearly.
    pub fn position(&self, bounds: ([f32; 3], [f32; 3])) -> Option<f32> {
        let axis = self.axis?;
        let (lo, hi) = bounds;
        let a = axis.index();
        let span = (hi[a] - lo[a]).max(0.001);
        Some(lo[a] + span * self.t.clamp(0.0, 1.0))
    }
}

/// The build plate, in millimeters (§6 M11): a 220 mm bed with a line every
/// 10 mm — a Prusa/Ender-sized square, which is the bed most parts on this
/// machine are printed on.
pub const PLATE_MM: f32 = 220.0;
pub const GRID_MM: f32 = 10.0;

/// Vertical field of view. 35° is a mild lens: wide enough that a part reads
/// as solid rather than as an orthographic elevation, narrow enough that
/// nothing at the edge of the plate looks bent.
const FOV_Y: f32 = 35.0_f32.to_radians();

/// How much room the fit leaves around the model. A part touching all four
/// edges of the window reads as cropped even when it is not.
const FIT_MARGIN: f32 = 1.25;

/// How far the elevation may go before the camera is looking straight down and
/// the up vector stops meaning anything. 87° rather than 90°: the pole flip is
/// not a thing to clamp *at*, it is a thing to stay short of.
const ELEVATION_LIMIT: f32 = 87.0_f32.to_radians();

/// One wheel notch, as a multiplier on the distance. Dolly is exponential
/// because distance is: a step that moves 10 mm is a leap at 30 mm away and
/// nothing at all at 3000.
const DOLLY_RATE: f32 = 0.012;

/// How much of a plane's normal has to survive the projection into the window
/// before a drag along it means anything (see [`Orbit::screen_normal`]).
///
/// 0.1 is about six degrees off the view direction. Below it the plane is being
/// looked at almost exactly end-on: its whole screen presence is a line, the
/// gain needed to keep it under the pointer is ten-fold and climbing, and the
/// gesture is one nobody makes on purpose — you turn the part first. Refusing
/// there costs a hand nothing and is what keeps the arithmetic bounded.
const EDGE_ON: f32 = 0.1;

/// Radians of orbit per point of drag. A full turn is a little under two
/// window widths, which is the rate every CAD tool on the machine uses.
const ORBIT_RATE: f32 = 0.0075;

/// One `=`/`-` press, in the same units the wheel speaks. A little larger than
/// a notch, the way the keyboard zoom is a little larger than a wheel tick
/// everywhere else in the app.
pub const KEY_DOLLY: f32 = 30.0;

/// The target format, matching `video.rs`: egui samples user textures as
/// sRGB-encoded values and the shader's last step is that encode, so `Unorm`
/// is right and `UnormSrgb` would apply it twice.
const TARGET_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

/// The orbit camera (§6 M11): azimuth, elevation, distance, target.
///
/// Four numbers rather than a matrix, because every gesture is a change to
/// exactly one of them — a drag is two angles, the wheel is the distance, the
/// middle button is the target — and a matrix would have to be decomposed back
/// into them to be moved at all.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Orbit {
    /// Around the model's up axis (z, the printing convention), in radians.
    pub azimuth: f32,
    /// Above the plate, clamped short of the poles.
    pub elevation: f32,
    pub distance: f32,
    pub target: [f32; 3],
    /// The distance a fit would choose, kept so `0` can put it back without
    /// re-reading the mesh.
    fit_distance: f32,
    fit_target: [f32; 3],
}

impl Default for Orbit {
    fn default() -> Orbit {
        Orbit {
            // Three-quarter view from above, the angle a slicer opens on: you
            // can see a top face, a front face and a side at once, which is
            // the only view that says "this is a solid object" in one frame.
            azimuth: -55.0_f32.to_radians(),
            elevation: 28.0_f32.to_radians(),
            distance: 200.0,
            target: [0.0; 3],
            fit_distance: 200.0,
            fit_target: [0.0; 3],
        }
    }
}

impl Orbit {
    /// Frame `mesh` — the view a model opens at, and the one `0` and a
    /// double-click come back to.
    pub fn fit(scene: &Scene, aspect: f32) -> Orbit {
        let mut orbit = Orbit::default();
        orbit.refit(scene, aspect);
        orbit
    }

    /// Recompute the framing distance for `mesh` at `aspect`, leaving the
    /// angles alone. A window resize is a new aspect and the same model.
    pub fn refit(&mut self, scene: &Scene, aspect: f32) {
        let (lo, hi) = scene.bounds().unwrap_or(([0.0; 3], [10.0; 3]));
        let center = [
            (lo[0] + hi[0]) / 2.0,
            (lo[1] + hi[1]) / 2.0,
            (lo[2] + hi[2]) / 2.0,
        ];
        let radius = ((hi[0] - lo[0]).powi(2) + (hi[1] - lo[1]).powi(2) + (hi[2] - lo[2]).powi(2))
            .sqrt()
            / 2.0;
        let radius = radius.max(0.5);
        // The vertical field of view frames the height; a window wider than it
        // is tall frames the *width* through the same angle divided by the
        // aspect, so the tighter of the two is what a fit has to satisfy.
        let vertical = radius / (FOV_Y / 2.0).tan();
        let horizontal = radius / ((FOV_Y / 2.0).tan() * aspect.max(0.05));
        self.fit_distance = vertical.max(horizontal) * FIT_MARGIN;
        self.fit_target = center;
        self.distance = self.fit_distance;
        self.target = center;
    }

    /// `0` and a double-click: back to the framing, angles included.
    pub fn reframe(&mut self) {
        let fitted = Orbit {
            fit_distance: self.fit_distance,
            fit_target: self.fit_target,
            distance: self.fit_distance,
            target: self.fit_target,
            ..Orbit::default()
        };
        *self = fitted;
    }

    /// A drag: two angles, and the elevation clamped short of the pole so the
    /// up vector never flips under the camera.
    pub fn orbit_by(&mut self, dx: f32, dy: f32) {
        self.azimuth -= dx * ORBIT_RATE;
        self.elevation =
            (self.elevation + dy * ORBIT_RATE).clamp(-ELEVATION_LIMIT, ELEVATION_LIMIT);
        // Wrapped rather than allowed to grow: a long spin should not lose
        // precision, and the angle is only ever read through sin and cos.
        if self.azimuth.abs() > std::f32::consts::TAU {
            self.azimuth %= std::f32::consts::TAU;
        }
    }

    /// The wheel, and `=`/`-`. Exponential, and never through the target.
    pub fn dolly(&mut self, amount: f32) {
        self.distance = (self.distance * (amount * DOLLY_RATE).exp())
            .clamp(self.fit_distance / 50.0, self.fit_distance * 20.0);
    }

    /// One point of drag, in millimeters at the target's depth. The whole of
    /// what makes a drag move the scene by the amount the hand moved.
    pub fn mm_per_point(&self, viewport_height: f32) -> f32 {
        2.0 * self.distance * (FOV_Y / 2.0).tan() / viewport_height.max(1.0)
    }

    /// **Where a world axis points on the screen.**
    ///
    /// Returns the unit screen direction of `axis`'s positive normal — x to the
    /// right, y *downwards*, which is the window's own convention and the
    /// pointer's — and how much of the normal survives the projection, 0 when
    /// it is aimed straight at the camera and 1 when it lies in the screen
    /// plane. The second number is the foreshortening: a plane whose normal is
    /// nearly edge-on to the viewer has to move further in the scene to move
    /// the same distance under the pointer, and dividing by it is what makes
    /// the plane track the hand rather than lag behind it.
    ///
    /// `None` when there is nothing left to project — the normal is within a
    /// few degrees of the view direction, where "along it" has no direction on
    /// the screen to be along.
    pub fn screen_normal(&self, axis: Axis) -> Option<((f32, f32), f32)> {
        let mut n = [0.0f32; 3];
        n[axis.index()] = 1.0;
        let (right, up) = self.basis();
        let p = (dot(right, n), -dot(up, n));
        let len = (p.0 * p.0 + p.1 * p.1).sqrt();
        if len < EDGE_ON {
            return None;
        }
        Some(((p.0 / len, p.1 / len), len))
    }

    /// Middle- or Shift-drag: slide the target across the screen plane, so the
    /// model moves with the hand at whatever distance it is being seen from.
    pub fn pan_by(&mut self, dx: f32, dy: f32, viewport_height: f32) {
        // One point of drag is this many millimeters at the target's depth.
        let scale = self.mm_per_point(viewport_height);
        let (right, up) = self.basis();
        for a in 0..3 {
            self.target[a] += (-dx * right[a] + dy * up[a]) * scale;
        }
    }

    /// Where the camera is.
    pub fn eye(&self) -> [f32; 3] {
        let (ce, se) = (self.elevation.cos(), self.elevation.sin());
        let (ca, sa) = (self.azimuth.cos(), self.azimuth.sin());
        [
            self.target[0] + self.distance * ce * ca,
            self.target[1] + self.distance * ce * sa,
            self.target[2] + self.distance * se,
        ]
    }

    /// The camera's right and up vectors, in world space.
    fn basis(&self) -> ([f32; 3], [f32; 3]) {
        let forward = normalize(sub(self.target, self.eye()));
        let right = normalize(cross(forward, [0.0, 0.0, 1.0]));
        let up = cross(right, forward);
        (right, up)
    }

    /// A near plane that adapts to the distance: a fixed one either clips a
    /// part being inspected up close or throws away all the depth precision on
    /// a part being looked at from across the room.
    fn planes(&self) -> (f32, f32) {
        let near = (self.distance / 100.0).max(0.01);
        (near, self.distance * 10.0 + PLATE_MM * 4.0)
    }
}

/// The uniform block, laid out to match the WGSL struct.
#[repr(C)]
#[derive(Clone, Copy)]
struct Uniforms {
    view_proj: [f32; 16],
    view: [f32; 16],
    /// rgb + a rim strength.
    top: [f32; 4],
    bottom: [f32; 4],
    /// The plate's line color; `a` is the alpha the lines are drawn at.
    grid: [f32; 4],
    /// The section plane (§6 M14): a normal and an offset, a zero normal for
    /// "nothing is cut".
    section: [f32; 4],
    /// What the section's outline is drawn in.
    cut: [f32; 4],
    /// The wireframe's color and alpha, which change with the mode: ink over
    /// the lit surface, light with the surface gone.
    wire: [f32; 4],
}

impl Uniforms {
    fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(std::mem::size_of::<Uniforms>());
        for chunk in [
            self.view_proj.as_slice(),
            self.view.as_slice(),
            self.top.as_slice(),
            self.bottom.as_slice(),
            self.grid.as_slice(),
            self.section.as_slice(),
            self.cut.as_slice(),
            self.wire.as_slice(),
        ] {
            for v in chunk {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        out
    }
}

const WGSL: &str = r#"
struct Uniforms {
    view_proj: mat4x4<f32>,
    view: mat4x4<f32>,
    top: vec4<f32>,
    bottom: vec4<f32>,
    grid: vec4<f32>,
    section: vec4<f32>,
    cut: vec4<f32>,
    wire: vec4<f32>,
};
@group(0) @binding(0) var<uniform> u: Uniforms;

// The section plane (§6 M14). A zero normal is "nothing is cut", and
// everything on the far side of the plane is thrown away — the cut is open, so
// nothing is drawn in its place and what shows is the object's own inside.
fn sectioned(world: vec3<f32>) -> bool {
    if (dot(u.section.xyz, u.section.xyz) < 0.5) { return false; }
    return dot(u.section.xyz, world) > u.section.w;
}

struct MeshOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) nv: vec3<f32>,
    @location(1) world: vec3<f32>,
};

@vertex
fn vs_mesh(@location(0) pos: vec3<f32>, @location(1) normal: vec3<f32>) -> MeshOut {
    var out: MeshOut;
    out.clip = u.view_proj * vec4<f32>(pos, 1.0);
    out.nv = (u.view * vec4<f32>(normal, 0.0)).xyz;
    out.world = pos;
    return out;
}

// sRGB encode, the same last step the frame shader takes — the target is
// Unorm, so the curve has to be applied here or the picture is dark.
fn encode(c: vec3<f32>) -> vec3<f32> {
    let lo = c * 12.92;
    let hi = 1.055 * pow(max(c, vec3<f32>(0.0)), vec3<f32>(1.0 / 2.4)) - 0.055;
    return select(hi, lo, c <= vec3<f32>(0.0031308));
}

@fragment
fn fs_mesh(in: MeshOut) -> @location(0) vec4<f32> {
    if (sectioned(in.world)) { discard; }
    // Two-sided: a mesh with a face wound the wrong way is a mesh someone
    // still wants to look at, and a black hole in the middle of a part reads
    // as a rendering bug rather than as a modeling one. The normal itself
    // already carries the crease — `crease_normals` decided, per triangle
    // corner, whether this is a curve or an edge.
    var n = normalize(in.nv);
    if (n.z < 0.0) { n = -n; }

    // The hemisphere: sky above, ground below, mixed by how far up the normal
    // points in the *view*, so the light stays put as the model turns.
    let sky = clamp(n.y * 0.5 + 0.5, 0.0, 1.0);
    let base = mix(u.bottom.rgb, u.top.rgb, sky);

    // One soft key from over the viewer's left shoulder. It is what gives a
    // curved surface its gradient; the hemisphere alone is flat.
    let key = normalize(vec3<f32>(-0.35, 0.55, 0.75));
    let lambert = clamp(dot(n, key), 0.0, 1.0);

    // The rim: the silhouette is where a normal turns away from the camera,
    // and brightening it is what separates a part from the background without
    // an outline pass.
    let rim = pow(1.0 - clamp(n.z, 0.0, 1.0), 3.0) * u.top.a;

    let lit = base * (0.42 + 0.68 * lambert) + vec3<f32>(rim);
    return vec4<f32>(encode(lit), 1.0);
}

struct GridOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) shade: f32,
};

@vertex
fn vs_grid(@location(0) pos: vec3<f32>, @location(1) shade: f32) -> GridOut {
    var out: GridOut;
    out.clip = u.view_proj * vec4<f32>(pos, 1.0);
    out.shade = shade;
    return out;
}

@fragment
fn fs_grid(in: GridOut) -> @location(0) vec4<f32> {
    return vec4<f32>(encode(u.grid.rgb * in.shade), u.grid.a * in.shade);
}

// The section's own outline, drawn with the plate's vertex layout: the shade
// is the alpha, so the four sides of the rectangle can fade at their ends.
@fragment
fn fs_cut(in: GridOut) -> @location(0) vec4<f32> {
    return vec4<f32>(encode(u.cut.rgb), u.cut.a * in.shade);
}

// The wireframe (Space, on a model). The plate's vertex shape with the world
// position carried through, because a wireframe has to be cut by the section
// plane exactly as the surface it describes is — an edge left hanging in the
// open half of a cut would be describing geometry that is not being drawn.
//
// Its color comes in as a uniform because it has to change with the mode:
// over the lit surface the edges are *ink*, and with the surface gone they are
// the only thing on screen and have to be light enough to read off the
// background. Neutral either way — the one warm thing in the scene is the cut.
struct WireOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) world: vec3<f32>,
};

@vertex
fn vs_wire(@location(0) pos: vec3<f32>, @location(1) shade: f32) -> WireOut {
    var out: WireOut;
    out.clip = u.view_proj * vec4<f32>(pos, 1.0);
    out.world = pos;
    return out;
}

@fragment
fn fs_wire(in: WireOut) -> @location(0) vec4<f32> {
    if (sectioned(in.world)) { discard; }
    return vec4<f32>(encode(u.wire.rgb), u.wire.a);
}

// A G-code toolpath (§6 M14): a line list carrying its own color, which is
// the layer ramp computed on the CPU. No shading at all — an extrusion has no
// surface, and lighting a line would be inventing one.
struct PathOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) rgb: vec3<f32>,
    @location(1) world: vec3<f32>,
};

@vertex
fn vs_path(@location(0) pos: vec3<f32>, @location(1) rgb: vec3<f32>) -> PathOut {
    var out: PathOut;
    out.clip = u.view_proj * vec4<f32>(pos, 1.0);
    out.rgb = rgb;
    out.world = pos;
    return out;
}

@fragment
fn fs_path(in: PathOut) -> @location(0) vec4<f32> {
    if (sectioned(in.world)) { discard; }
    return vec4<f32>(encode(in.rgb), 1.0);
}

// **There is no second path pipeline**, and the reason is 2026-08-08's removal
// of the ghost: a reveal used to draw the whole toolpath faintly behind the
// printed prefix, and what it actually did was tell you the answer before the
// question. A print being scrubbed shows what has been printed and the move in
// flight, and nothing else.
"#;

/// One vertex of the plate: a point and how bright its line is.
#[repr(C)]
#[derive(Clone, Copy)]
struct GridVertex {
    pos: [f32; 3],
    shade: f32,
}

/// The offscreen target and its registration with egui.
struct Target {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    _depth: wgpu::Texture,
    depth_view: wgpu::TextureView,
    id: egui::TextureId,
    width: u32,
    height: u32,
}

/// A rendered view: an egui texture and the pixel size it was drawn at.
#[derive(Clone, Copy)]
pub struct ViewTex {
    pub id: egui::TextureId,
    pub width: u32,
    pub height: u32,
}

/// **How the model is drawn** — `Space`'s three positions on a 3D file.
///
/// The middle one is the useful one and the reason there are three: a mesh's
/// *shape* is in its surface and its *topology* is in its edges, and the only
/// way to see how a part was built is to look at both at once. Wireframe alone
/// is the x-ray — no surface, so nothing is hidden — which is the question
/// "what is inside this" asked of a part you cannot cut open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Wire {
    #[default]
    Solid,
    /// Edges only — the x-ray, and named for what is drawn rather than for the
    /// mode, so the enum does not repeat its own name.
    Edges,
    Both,
}

impl Wire {
    fn next(self) -> Wire {
        match self {
            Wire::Solid => Wire::Edges,
            Wire::Edges => Wire::Both,
            Wire::Both => Wire::Solid,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Wire::Solid => "Solid",
            Wire::Edges => "Wireframe",
            Wire::Both => "Solid + wireframe",
        }
    }

    fn draws_surface(self) -> bool {
        !matches!(self, Wire::Edges)
    }

    fn draws_edges(self) -> bool {
        !matches!(self, Wire::Solid)
    }
}

pub struct ModelRenderer {
    mesh_pipeline: wgpu::RenderPipeline,
    grid_pipeline: wgpu::RenderPipeline,
    /// A toolpath's lines (§6 M14) — the plate's pipeline with a color per
    /// vertex instead of a brightness.
    path_pipeline: wgpu::RenderPipeline,
    /// The section's outline, which is the same line list drawn over
    /// everything: an affordance you cannot see is not one.
    cut_pipeline: wgpu::RenderPipeline,
    /// The mesh's own edges, as lines.
    wire_pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    target: Option<Target>,
    /// The uploaded mesh: positions+normals interleaved, one vertex per
    /// triangle corner, and how many there are.
    buffers: Option<(wgpu::Buffer, u32)>,
    /// The uploaded toolpath: positions and layer colors, two vertices a
    /// segment.
    path: Option<(wgpu::Buffer, u32)>,
    /// The two vertices of the move **in flight** during a reveal, rewritten
    /// rather than reallocated (see [`PARTIAL_BYTES`]).
    partial: wgpu::Buffer,
    grid: Option<(wgpu::Buffer, u32)>,
    section: Option<(wgpu::Buffer, u32)>,
    /// The mesh's edges, **built the first time anybody asks for them**: a
    /// deduplicated edge list is the size of the mesh again, and a session
    /// that never presses Space must not pay for one.
    wire: Option<(wgpu::Buffer, u32)>,
    mode: Wire,
    /// What the target already holds, so a redraw that changed nothing costs
    /// nothing — the same bargain `video.rs` makes per decoded frame.
    drawn: Option<(Orbit, [u32; 4], u32, u32, RevealKey)>,
}

/// Two vertices of the path layout — position and color, three floats each.
const PARTIAL_BYTES: usize = 48;

/// **What of a toolpath is on screen** (the review's third item).
///
/// `None` everywhere else in this file means "all of it", which is what a mesh
/// and an untouched `.gcode` both are.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reveal {
    /// How many complete extrusions have been printed.
    pub complete: u32,
    /// The move being laid down right now: its two ends and its color, already
    /// in the vertex layout, with the far end pulled back to where the nozzle
    /// has actually got to.
    pub partial: Option<[f32; 12]>,
}

/// The cache key a reveal contributes: enough to notice a change, and cheap
/// enough to compare every frame.
type RevealKey = Option<(u32, u32)>;

impl Reveal {
    /// **What is on screen when `complete` moves are down and the next one is
    /// `fraction` of the way through it** — the one place the reveal is built,
    /// so the view and the print export cannot disagree about what a print
    /// half-drawn looks like.
    pub fn of(toolpath: &dlv_doc::Toolpath, complete: usize, fraction: f32) -> Reveal {
        // The move in flight, colored by its own layer exactly as the buffer
        // behind it is — `path_vertices` computes the same ramp.
        let partial = (fraction > 0.0)
            .then(|| toolpath.extrusions.get(complete))
            .flatten()
            .map(|e| {
                let last = toolpath.layer_count().saturating_sub(1).max(1) as f32;
                let rgb = layer_color(e.layer as f32 / last);
                partial_vertices(e, fraction, rgb)
            });
        Reveal {
            complete: complete as u32,
            partial,
        }
    }

    /// The reveal at a microsecond of the print's own clock — what the print
    /// export walks, one frame at a time.
    pub fn at_us(toolpath: &dlv_doc::Toolpath, us: i64) -> Reveal {
        let (complete, fraction) = toolpath.at_us(us);
        Reveal::of(toolpath, complete, fraction)
    }

    fn key(this: Option<&Reveal>) -> RevealKey {
        this.map(|r| {
            let tip = r
                .partial
                .map(|p| p[6].to_bits() ^ p[7].to_bits() ^ p[8].to_bits())
                .unwrap_or(0);
            (r.complete, tip)
        })
    }
}

impl ModelRenderer {
    pub fn new(device: &wgpu::Device) -> ModelRenderer {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("dlv-mesh"),
            source: wgpu::ShaderSource::Wgsl(WGSL.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("dlv-mesh-bind"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("dlv-mesh-pipeline"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let depth = |write: bool| {
            Some(wgpu::DepthStencilState {
                format: DEPTH_FORMAT,
                depth_write_enabled: Some(write),
                depth_compare: Some(wgpu::CompareFunction::Less),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            })
        };
        let mesh_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("dlv-mesh"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_mesh"),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: 24,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &[
                        wgpu::VertexAttribute {
                            format: wgpu::VertexFormat::Float32x3,
                            offset: 0,
                            shader_location: 0,
                        },
                        wgpu::VertexAttribute {
                            format: wgpu::VertexFormat::Float32x3,
                            offset: 12,
                            shader_location: 1,
                        },
                    ],
                }],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_mesh"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: TARGET_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            // **No back-face culling**, which is the same decision the
            // two-sided fragment shader makes: an STL from a scan or a boolean
            // is regularly wound inconsistently, and a viewer that culled would
            // show holes in a part that prints perfectly well.
            primitive: wgpu::PrimitiveState {
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: depth(true),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let grid_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("dlv-plate"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_grid"),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: 16,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &[
                        wgpu::VertexAttribute {
                            format: wgpu::VertexFormat::Float32x3,
                            offset: 0,
                            shader_location: 0,
                        },
                        wgpu::VertexAttribute {
                            format: wgpu::VertexFormat::Float32,
                            offset: 12,
                            shader_location: 1,
                        },
                    ],
                }],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_grid"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: TARGET_FORMAT,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::COLOR,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::LineList,
                ..Default::default()
            },
            // Tested against the model but not written: the plate is behind
            // whatever is standing on it, and two grid lines crossing must not
            // fight over which one is nearer.
            depth_stencil: depth(false),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        // The toolpath and the cut are the plate's pipeline twice more: same
        // vertex shape, same topology, one different fragment each.
        let line_pipeline =
            |label: &str, vs: &str, fs: &str, stride: u64, format, blend, depth_state| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(label),
                    layout: Some(&pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &shader,
                        entry_point: Some(vs),
                        buffers: &[wgpu::VertexBufferLayout {
                            array_stride: stride,
                            step_mode: wgpu::VertexStepMode::Vertex,
                            attributes: &[
                                wgpu::VertexAttribute {
                                    format: wgpu::VertexFormat::Float32x3,
                                    offset: 0,
                                    shader_location: 0,
                                },
                                wgpu::VertexAttribute {
                                    format,
                                    offset: 12,
                                    shader_location: 1,
                                },
                            ],
                        }],
                        compilation_options: Default::default(),
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &shader,
                        entry_point: Some(fs),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: TARGET_FORMAT,
                            blend,
                            write_mask: wgpu::ColorWrites::COLOR,
                        })],
                        compilation_options: Default::default(),
                    }),
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::LineList,
                        ..Default::default()
                    },
                    depth_stencil: depth_state,
                    multisample: wgpu::MultisampleState::default(),
                    multiview_mask: None,
                    cache: None,
                })
            };
        let path_pipeline = line_pipeline(
            "dlv-path",
            "vs_path",
            "fs_path",
            24,
            wgpu::VertexFormat::Float32x3,
            None,
            depth(true),
        );
        // **Over everything, deliberately.** The outline sits exactly on the
        // plane the geometry was cut at, so a depth test would z-fight with the
        // walls it is describing — and the whole job of the outline is to say
        // where the cut is, which it cannot do from behind the part.
        let cut_pipeline = line_pipeline(
            "dlv-cut",
            "vs_grid",
            "fs_cut",
            16,
            wgpu::VertexFormat::Float32,
            Some(wgpu::BlendState::ALPHA_BLENDING),
            Some(wgpu::DepthStencilState {
                format: DEPTH_FORMAT,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::Always),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
        );
        // **`LessEqual`, and no depth write.** The edges are the surface's own
        // corners, so drawn against `Less` they lose the tie to the triangles
        // they belong to and come out stitched — and a depth bias is a
        // polygon's tool, which does nothing for a line. Letting them win ties
        // puts them exactly on the surface, which is where they are.
        let wire_pipeline = line_pipeline(
            "dlv-wire",
            "vs_wire",
            "fs_wire",
            16,
            wgpu::VertexFormat::Float32,
            Some(wgpu::BlendState::ALPHA_BLENDING),
            Some(wgpu::DepthStencilState {
                format: DEPTH_FORMAT,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
        );
        // One segment's worth of vertices, written afresh whenever the move in
        // flight changes. A buffer rather than a growing one: the partial move
        // is always exactly one line, and re-creating a 48-byte buffer every
        // frame of a playback is an allocation per frame for no reason.
        let partial = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("dlv-path-partial"),
            size: PARTIAL_BYTES as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        ModelRenderer {
            mesh_pipeline,
            grid_pipeline,
            path_pipeline,
            cut_pipeline,
            wire_pipeline,
            layout,
            target: None,
            buffers: None,
            path: None,
            partial,
            grid: None,
            section: None,
            wire: None,
            mode: Wire::Solid,
            drawn: None,
        }
    }

    /// Draw the mesh in `mode` from now on, building the edge list the first
    /// time one is wanted.
    ///
    /// A toolpath has no surface and no edges — it *is* lines — so the mode is
    /// stored and never used there, which is what lets the caller refuse the
    /// key with a sentence rather than this function refusing it silently.
    pub fn set_wire(&mut self, device: &wgpu::Device, scene: &Scene, mode: Wire) {
        self.mode = mode;
        if mode.draws_edges() && self.wire.is_none() {
            if let Scene::Mesh(mesh) = scene {
                let vertices = wire_vertices(mesh);
                let count = (vertices.len() / 16) as u32;
                self.wire = Some((
                    buffer(
                        device,
                        "dlv-wire-vertices",
                        &vertices,
                        wgpu::BufferUsages::VERTEX,
                    ),
                    count,
                ));
            }
        }
        self.drawn = None;
    }

    pub fn wire(&self) -> Wire {
        self.mode
    }

    /// Put a mesh on the GPU, and build the plate that goes under it.
    ///
    /// **The crease is applied here** — see [`crease_normals`]. The buffer is
    /// therefore one vertex per triangle *corner* rather than the mesh's own
    /// deduplicated list: a corner where three faces meet at right angles
    /// needs three different normals, and the deduplicated vertex has one. The
    /// mesh keeps its dedup, which is what makes "watertight" answerable, and
    /// the drawing keeps its edges.
    pub fn upload(&mut self, device: &wgpu::Device, scene: &Scene) {
        match scene {
            Scene::Mesh(mesh) => {
                let vertices = crease_normals(mesh);
                let count = (vertices.len() / 24) as u32;
                self.buffers = Some((
                    buffer(
                        device,
                        "dlv-mesh-vertices",
                        &vertices,
                        wgpu::BufferUsages::VERTEX,
                    ),
                    count,
                ));
                self.path = None;
            }
            // A toolpath goes up as it is read: two vertices a segment, each
            // carrying its layer's color. No dedup and no index buffer — a
            // line list *is* the file's own structure, and interning the
            // corners would buy nothing a mesh's watertight test is not asking
            // for.
            Scene::Path(toolpath) => {
                let vertices = path_vertices(toolpath);
                let count = (vertices.len() / 24) as u32;
                self.path = Some((
                    buffer(
                        device,
                        "dlv-path-vertices",
                        &vertices,
                        wgpu::BufferUsages::VERTEX,
                    ),
                    count,
                ));
                self.buffers = None;
            }
        }
        let plate = plate_lines(scene.bounds().unwrap_or(([0.0; 3], [0.0; 3])));
        let mut bytes: Vec<u8> = Vec::with_capacity(plate.len() * 16);
        for v in &plate {
            for a in v.pos {
                bytes.extend_from_slice(&a.to_le_bytes());
            }
            bytes.extend_from_slice(&v.shade.to_le_bytes());
        }
        self.grid = Some((
            buffer(device, "dlv-plate", &bytes, wgpu::BufferUsages::VERTEX),
            plate.len() as u32,
        ));
        self.section = None;
        // A new scene's edges are a new edge list, and it is built on demand.
        self.wire = None;
        self.drawn = None;
    }

    /// The section plane's outline (§6 M14), rebuilt whenever the plane moves.
    ///
    /// It is the rectangle where the plane crosses the part's bounding box,
    /// blown out by a few percent so it reads as a *frame* around the cut
    /// rather than as an edge of it. §6 M14 asks for an affordance and leaves
    /// the choice open: an outline rather than a fill, because a filled plane
    /// over an open cut looks exactly like the cap the milestone decided not to
    /// draw.
    pub fn upload_section(
        &mut self,
        device: &wgpu::Device,
        bounds: ([f32; 3], [f32; 3]),
        section: Section,
    ) {
        let Some(axis) = section.axis else {
            self.section = None;
            self.drawn = None;
            return;
        };
        let (lo, hi) = bounds;
        let a = axis.index();
        // Where the plane *is* rather than the shader's signed offset: the
        // outline stays exactly where it was when a `W` flips which half is
        // kept, because the plane did not move — only the side did.
        let plane = section.position(bounds).unwrap_or(lo[a]);
        // The two axes the rectangle lies in.
        let (u, v) = match a {
            0 => (1, 2),
            1 => (0, 2),
            _ => (0, 1),
        };
        let out = |i: usize| (hi[i] - lo[i]).max(1.0) * SECTION_MARGIN;
        let (u0, u1) = (lo[u] - out(u), hi[u] + out(u));
        let (v0, v1) = (lo[v] - out(v), hi[v] + out(v));
        let corner = |cu: f32, cv: f32| {
            let mut p = [0.0f32; 3];
            p[a] = plane;
            p[u] = cu;
            p[v] = cv;
            GridVertex { pos: p, shade: 1.0 }
        };
        let c = [
            corner(u0, v0),
            corner(u1, v0),
            corner(u1, v1),
            corner(u0, v1),
        ];
        let mut verts: Vec<GridVertex> = Vec::with_capacity(8);
        for i in 0..4 {
            verts.push(c[i]);
            verts.push(c[(i + 1) % 4]);
        }
        let mut bytes: Vec<u8> = Vec::with_capacity(verts.len() * 16);
        for v in &verts {
            for a in v.pos {
                bytes.extend_from_slice(&a.to_le_bytes());
            }
            bytes.extend_from_slice(&v.shade.to_le_bytes());
        }
        self.section = Some((
            buffer(device, "dlv-cut", &bytes, wgpu::BufferUsages::VERTEX),
            verts.len() as u32,
        ));
        self.drawn = None;
    }

    /// The view already rendered, if it is still current.
    pub fn current(
        &self,
        orbit: &Orbit,
        plane: [f32; 4],
        reveal: Option<&Reveal>,
        width: u32,
        height: u32,
    ) -> Option<ViewTex> {
        let target = self.target.as_ref()?;
        if self.drawn? != (*orbit, plane_key(plane), width, height, Reveal::key(reveal)) {
            return None;
        }
        Some(ViewTex {
            id: target.id,
            width: target.width,
            height: target.height,
        })
    }

    /// Draw the model at `orbit` into the on-screen target, unless that is
    /// already what is in it.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        renderer: &mut egui_wgpu::Renderer,
        orbit: &Orbit,
        plane: [f32; 4],
        reveal: Option<&Reveal>,
        width: u32,
        height: u32,
    ) -> Option<ViewTex> {
        if self.buffers.is_none() && self.path.is_none() {
            return None;
        }
        if let Some(tex) = self.current(orbit, plane, reveal, width, height) {
            return Some(tex);
        }
        self.ensure_target(device, renderer, width.max(1), height.max(1));
        if let Some(partial) = reveal.and_then(|r| r.partial) {
            queue.write_buffer(&self.partial, 0, &partial_bytes(&partial));
        }
        let target = self.target.as_ref()?;
        self.pass(
            device,
            queue,
            &target.view,
            &target.depth_view,
            orbit,
            plane,
            reveal,
            width,
            height,
        );
        self.drawn = Some((*orbit, plane_key(plane), width, height, Reveal::key(reveal)));
        Some(ViewTex {
            id: target.id,
            width: target.width,
            height: target.height,
        })
    }

    /// The export (§6 M11): the same pass at an arbitrary size, into a target
    /// of its own, read back as tightly packed RGBA.
    ///
    /// It borrows `&self` and touches neither the on-screen target nor the
    /// cache, so exporting never disturbs what is on screen.
    #[allow(clippy::too_many_arguments)]
    pub fn render_to_rgba(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        orbit: &Orbit,
        plane: [f32; 4],
        reveal: Option<&Reveal>,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>, String> {
        if self.buffers.is_none() && self.path.is_none() {
            return Err("no model loaded".into());
        }
        if let Some(partial) = reveal.and_then(|r| r.partial) {
            queue.write_buffer(&self.partial, 0, &partial_bytes(&partial));
        }
        let (width, height) = (width.max(1), height.max(1));
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("dlv-mesh-export"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TARGET_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let depth = depth_texture(device, width, height);
        let depth_view = depth.create_view(&wgpu::TextureViewDescriptor::default());
        self.pass(
            device,
            queue,
            &view,
            &depth_view,
            orbit,
            plane,
            reveal,
            width,
            height,
        );

        // `copy_texture_to_buffer` wants rows aligned to 256 bytes — the same
        // de-padding `graphics::capture_frame` does, for the same reason.
        let unpadded = width as usize * 4;
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize;
        let padded = unpadded.div_ceil(align) * align;
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("dlv-mesh-readback"),
            size: (padded * height as usize) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("dlv-mesh-readback"),
        });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded as u32),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([encoder.finish()]);

        let slice = readback.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            })
            .map_err(|e| format!("poll: {e}"))?;
        rx.recv()
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("map: {e}"))?;
        let data = slice.get_mapped_range();
        let mut rgba = Vec::with_capacity(unpadded * height as usize);
        for row in 0..height as usize {
            let start = row * padded;
            rgba.extend_from_slice(&data[start..start + unpadded]);
        }
        drop(data);
        readback.unmap();
        Ok(rgba)
    }

    /// The pass itself — the one place the model and its plate are drawn, run
    /// by both the on-screen render and the export so the two cannot diverge.
    #[allow(clippy::too_many_arguments)]
    fn pass(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        color: &wgpu::TextureView,
        depth: &wgpu::TextureView,
        orbit: &Orbit,
        plane: [f32; 4],
        reveal: Option<&Reveal>,
        width: u32,
        height: u32,
    ) {
        let aspect = width as f32 / height.max(1) as f32;
        let (near, far) = orbit.planes();
        let view = look_at(orbit.eye(), orbit.target);
        let proj = perspective(FOV_Y, aspect, near, far);
        let uniforms = Uniforms {
            view_proj: mul(proj, view),
            view,
            top: [0.86, 0.88, 0.94, 0.22],
            bottom: [0.16, 0.17, 0.22, 0.0],
            grid: [0.42, 0.45, 0.55, 0.55],
            section: plane,
            // Warm, and the only warm thing in the scene: the cut is the one
            // element that is the *viewer's* rather than the file's, and
            // nothing else on screen could be mistaken for it.
            cut: [0.96, 0.62, 0.24, 0.85],
            // Ink while there is a surface to draw it on, and the surface's own
            // light gray once there is not — the same lines either way, read
            // against whichever of the two grounds is behind them.
            wire: match self.mode {
                Wire::Edges => [0.72, 0.75, 0.84, 0.9],
                _ => [0.05, 0.06, 0.09, 0.8],
            },
        };
        let bytes = uniforms.bytes();
        let uniform_buffer = buffer(
            device,
            "dlv-mesh-uniforms",
            &bytes,
            wgpu::BufferUsages::UNIFORM,
        );
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("dlv-mesh-bind"),
            layout: &self.layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("dlv-mesh-draw"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("dlv-mesh-draw"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: color,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        // The app's own background, so a model letterboxes into
                        // the window rather than sitting on a slab of a
                        // different gray (§6 M11: "theme background").
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: crate::graphics::BG.r() as f64 / 255.0,
                            g: crate::graphics::BG.g() as f64 / 255.0,
                            b: crate::graphics::BG.b() as f64 / 255.0,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
            if let Some((vertices, count)) =
                self.buffers.as_ref().filter(|_| self.mode.draws_surface())
            {
                pass.set_pipeline(&self.mesh_pipeline);
                pass.set_bind_group(0, &bind_group, &[]);
                pass.set_vertex_buffer(0, vertices.slice(..));
                pass.draw(0..*count, 0..1);
            }
            // The edges go on straight after the surface and before the plate,
            // so the plate's lines still fade *behind* the part rather than
            // being drawn over its wireframe.
            if let Some((wire, count)) = self.wire.as_ref().filter(|_| self.mode.draws_edges()) {
                pass.set_pipeline(&self.wire_pipeline);
                pass.set_bind_group(0, &bind_group, &[]);
                pass.set_vertex_buffer(0, wire.slice(..));
                pass.draw(0..*count, 0..1);
            }
            if let Some((path, count)) = &self.path {
                pass.set_bind_group(0, &bind_group, &[]);
                match reveal {
                    // The whole print, which is what an untouched `.gcode` is.
                    None => {
                        pass.set_pipeline(&self.path_pipeline);
                        pass.set_vertex_buffer(0, path.slice(..));
                        pass.draw(0..*count, 0..1);
                    }
                    // **The reveal, in two draws** (the review's third item,
                    // shortened by one on 2026-08-08 when the ghost went): the
                    // prefix that has been printed, then the move in flight. It
                    // is two draws of two buffers rather than a rebuilt vertex
                    // buffer per frame, which is the whole reason a
                    // million-segment file can be played at all: the geometry
                    // never moves, only the count.
                    Some(r) => {
                        let drawn = (r.complete * 2).min(*count);
                        pass.set_pipeline(&self.path_pipeline);
                        pass.set_vertex_buffer(0, path.slice(..));
                        if drawn > 0 {
                            pass.draw(0..drawn, 0..1);
                        }
                        if r.partial.is_some() {
                            pass.set_vertex_buffer(0, self.partial.slice(..));
                            pass.draw(0..2, 0..1);
                        }
                    }
                }
            }
            if let Some((plate, count)) = &self.grid {
                pass.set_pipeline(&self.grid_pipeline);
                pass.set_bind_group(0, &bind_group, &[]);
                pass.set_vertex_buffer(0, plate.slice(..));
                pass.draw(0..*count, 0..1);
            }
            // Last, and over everything: where the cut is.
            if let Some((cut, count)) = &self.section {
                pass.set_pipeline(&self.cut_pipeline);
                pass.set_bind_group(0, &bind_group, &[]);
                pass.set_vertex_buffer(0, cut.slice(..));
                pass.draw(0..*count, 0..1);
            }
        }
        queue.submit([encoder.finish()]);
    }

    /// Drop the target and its egui registration — on quit, and whenever the
    /// viewer moves off a model.
    pub fn clear(&mut self, renderer: &mut egui_wgpu::Renderer) {
        if let Some(t) = self.target.take() {
            renderer.free_texture(&t.id);
        }
        self.buffers = None;
        self.path = None;
        self.grid = None;
        self.section = None;
        self.drawn = None;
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
            renderer.free_texture(&t.id);
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("dlv-mesh-target"),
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
        let depth = depth_texture(device, width, height);
        let depth_view = depth.create_view(&wgpu::TextureViewDescriptor::default());
        let id = renderer.register_native_texture(device, &view, wgpu::FilterMode::Linear);
        self.target = Some(Target {
            _texture: texture,
            view,
            _depth: depth,
            depth_view,
            id,
            width,
            height,
        });
        self.drawn = None;
    }
}

fn depth_texture(device: &wgpu::Device, width: u32, height: u32) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("dlv-mesh-depth"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: DEPTH_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    })
}

/// wgpu has no `create_buffer_init` without the util feature, and this is the
/// whole of what that would have been.
fn buffer(
    device: &wgpu::Device,
    label: &str,
    bytes: &[u8],
    usage: wgpu::BufferUsages,
) -> wgpu::Buffer {
    // A zero-length buffer is not a thing wgpu will make, and an empty mesh is
    // a thing a file can contain; the size must also be a multiple of four to
    // be mapped at creation.
    let mut data = bytes.to_vec();
    while data.len() < 4 || !data.len().is_multiple_of(4) {
        data.push(0);
    }
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: data.len() as u64,
        usage,
        mapped_at_creation: true,
    });
    buffer
        .slice(..)
        .get_mapped_range_mut()
        .copy_from_slice(&data);
    buffer.unmap();
    buffer
}

/// cos 25°. Two faces meeting at a shallower angle than that are a **curve**
/// being approximated and should shade as one; anything sharper is an **edge**
/// the model was drawn with, and smoothing it away is the difference between a
/// cube and a beanbag.
const CREASE_COS: f32 = 0.906;

/// Turn `mesh` into a triangle-corner vertex buffer, deciding per corner
/// whether it takes the vertex's smooth normal or its own face's.
///
/// `model.rs` computes one **angle-weighted** normal per deduplicated vertex,
/// which is exactly right for a surface that curves — a sphere's facets agree
/// with their vertices and shade smooth — and exactly wrong for one that does
/// not, since a cube's eight corners each average three faces at right angles.
/// The test is the angle between the two: where they disagree by more than
/// [`CREASE_COS`], the file drew an edge and the face normal is the truth.
///
/// This is a *drawing* decision and it lives on the drawing side. Splitting the
/// vertices in `model.rs` instead would undo the dedup that
/// `Mesh::is_watertight` and the volume are computed from.
fn crease_normals(mesh: &Mesh) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(mesh.indices.len() * 24);
    for tri in mesh.indices.as_chunks::<3>().0 {
        let p: Vec<[f32; 3]> = tri
            .iter()
            .map(|i| mesh.positions.get(*i as usize).copied().unwrap_or([0.0; 3]))
            .collect();
        let face = normalize(cross(sub(p[1], p[0]), sub(p[2], p[0])));
        for (corner, index) in tri.iter().enumerate() {
            let smooth = mesh.normals.get(*index as usize).copied().unwrap_or(face);
            let n = if dot(smooth, face) > CREASE_COS {
                smooth
            } else {
                face
            };
            for v in p[corner].iter().chain(n.iter()) {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
    out
}

/// The mesh's edges as a line list, **deduplicated**.
///
/// The dedup is not an optimization, it is what makes the picture right: every
/// interior edge is shared by two triangles, so drawing them per triangle
/// draws each one twice — which over a blended line is visibly darker than the
/// silhouette edges that really are drawn once. It halves the buffer as well,
/// and this is the one buffer in the file that is built lazily precisely
/// because it is the size of the mesh all over again.
///
/// It reads the mesh's **deduplicated** indices rather than the corner-split
/// vertices `crease_normals` produces, so an edge is one pair of vertex
/// numbers and the `HashSet` can recognize it — which is the same reason the
/// dedup exists in `model.rs` at all.
fn wire_vertices(mesh: &Mesh) -> Vec<u8> {
    let mut seen: std::collections::HashSet<(u32, u32)> =
        std::collections::HashSet::with_capacity(mesh.indices.len());
    let mut out: Vec<u8> = Vec::with_capacity(mesh.indices.len() * 32);
    for tri in mesh.indices.as_chunks::<3>().0 {
        for (a, b) in [(tri[0], tri[1]), (tri[1], tri[2]), (tri[2], tri[0])] {
            if !seen.insert((a.min(b), a.max(b))) {
                continue;
            }
            for i in [a, b] {
                let p = mesh.positions.get(i as usize).copied().unwrap_or([0.0; 3]);
                for v in p {
                    out.extend_from_slice(&v.to_le_bytes());
                }
                // The shade slot the line layout carries. The wireframe's own
                // color is a uniform, so every vertex is simply "on".
                out.extend_from_slice(&1.0f32.to_le_bytes());
            }
        }
    }
    out
}

/// **The build plate** (§6 M11): a 220 mm square at z = 0 with a line every
/// 10 mm, so a part's size is legible without reading a number.
///
/// It is centered on the model's own footprint, snapped to the 10 mm lattice —
/// not on the world origin. A part authored 400 mm from the origin (which is
/// what a CAD assembly exports) would otherwise be framed with the plate
/// entirely off screen, and a scale reference nobody can see is not one. The
/// snap is what keeps the lines an honest 10 mm apart rather than an arbitrary
/// offset from wherever the part happened to sit.
///
/// **It grows to fit** (the hands-on review's sixth item). 220 mm is the
/// minimum and the default, and a part bigger than that gets more 10 mm lines
/// until the whole footprint is on the plate with a cell to spare — see
/// [`plate_half`]. A part hanging over the edge of the bed is a picture of a
/// print that fails, and this application draws neither a bed size it was told
/// nor a warning about one: the grid is a **ruler**, and a ruler that stops
/// short of the thing being measured has stopped being one.
fn plate_lines(bounds: ([f32; 3], [f32; 3])) -> Vec<GridVertex> {
    let (lo, hi) = bounds;
    let snap = |v: f32| (v / GRID_MM).round() * GRID_MM;
    let cx = snap((lo[0] + hi[0]) / 2.0);
    let cy = snap((lo[1] + hi[1]) / 2.0);
    let half = plate_half(bounds, (cx, cy));
    let steps = (half * 2.0 / GRID_MM).round() as i32;
    let mut out = Vec::with_capacity((steps as usize + 1) * 4);
    for i in 0..=steps {
        let t = -half + i as f32 * GRID_MM;
        // The two center lines are the axes and the two ends are the plate's
        // own edge: both read brighter, which is what turns a field of lines
        // into a *plate*.
        let shade = if i == 0 || i == steps {
            1.0
        } else if t == 0.0 {
            0.8
        } else {
            0.4
        };
        out.push(GridVertex {
            pos: [cx + t, cy - half, 0.0],
            shade,
        });
        out.push(GridVertex {
            pos: [cx + t, cy + half, 0.0],
            shade,
        });
        out.push(GridVertex {
            pos: [cx - half, cy + t, 0.0],
            shade,
        });
        out.push(GridVertex {
            pos: [cx + half, cy + t, 0.0],
            shade,
        });
    }
    out
}

/// **How big the plate is** — half of its side, in millimeters.
///
/// [`PLATE_MM`] over two is the floor and the answer for almost everything: a
/// 20 mm cube sits on the same 220 mm bed a 200 mm bracket does, and a plate
/// that resized itself around every part would stop being a scale reference at
/// all. Past that it grows by **whole 10 mm cells** — the lines stay where the
/// lattice puts them, so the plate gets bigger without the ruler's ticks moving
/// — until the footprint is inside it with one clear cell all the way round.
///
/// The clear cell is the point. Rounding up to *exactly* cover a part would put
/// the plate's own edge line under the part's outermost wall, which reads as an
/// overhang rather than as a fit; one cell of air says "it is on the bed" in the
/// same picture that says how big it is.
///
/// **The plate stays square**, because a build plate is one. Growing a rectangle
/// per axis would cover a long thin part in fewer lines and stop reading as a
/// bed; the cost is a few empty cells beside a 400 × 40 mm bar, which is what a
/// 400 × 40 mm bar looks like on a printer too.
///
/// The cap is a guard rather than a limit: a file whose bounds come back as
/// kilometers (a broken unit, a stray vertex at 1e9) would otherwise ask for a
/// hundred thousand lines, and the picture is already unreadable long before it.
fn plate_half(bounds: ([f32; 3], [f32; 3]), center: (f32, f32)) -> f32 {
    let (lo, hi) = bounds;
    let reach = [
        (lo[0] - center.0).abs(),
        (hi[0] - center.0).abs(),
        (lo[1] - center.1).abs(),
        (hi[1] - center.1).abs(),
    ]
    .into_iter()
    .fold(0.0f32, f32::max);
    if !reach.is_finite() {
        return PLATE_MM / 2.0;
    }
    let cells = (reach / GRID_MM).ceil() + 1.0;
    (cells * GRID_MM).clamp(PLATE_MM / 2.0, MAX_PLATE_MM / 2.0)
}

/// The guard on [`plate_half`] — a five-meter bed, which nothing real is and
/// which a bad file is well past.
const MAX_PLATE_MM: f32 = 5000.0;

/// How far past the bounding box the section's outline reaches, as a fraction
/// of the part. Enough to read as a frame around the cut, not so much that it
/// becomes a second object.
const SECTION_MARGIN: f32 = 0.04;

/// The move in flight, in the path pipeline's own vertex layout.
fn partial_bytes(v: &[f32; 12]) -> [u8; PARTIAL_BYTES] {
    let mut out = [0u8; PARTIAL_BYTES];
    for (i, f) in v.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&f.to_le_bytes());
    }
    out
}

/// **The move being laid down right now**, as the two vertices that draw it:
/// the segment's start, and the point the nozzle has got to along it.
///
/// This is the whole difference between a reveal and a slideshow. Without it
/// each line pops into existence complete, and the eye reads a list of moves
/// appearing; with it there is a point traveling along a line, which is a
/// nozzle. It costs one 48-byte write a frame.
pub fn partial_vertices(e: &dlv_doc::gcode::Extrusion, fraction: f32, rgb: [f32; 3]) -> [f32; 12] {
    let f = fraction.clamp(0.0, 1.0);
    let tip = [
        e.a[0] + (e.b[0] - e.a[0]) * f,
        e.a[1] + (e.b[1] - e.a[1]) * f,
        e.a[2] + (e.b[2] - e.a[2]) * f,
    ];
    [
        e.a[0], e.a[1], e.a[2], rgb[0], rgb[1], rgb[2], tip[0], tip[1], tip[2], rgb[0], rgb[1],
        rgb[2],
    ]
}

/// The uniform is floats and a cache key has to compare exactly, so the plane
/// is remembered as its bits.
fn plane_key(plane: [f32; 4]) -> [u32; 4] {
    [
        plane[0].to_bits(),
        plane[1].to_bits(),
        plane[2].to_bits(),
        plane[3].to_bits(),
    ]
}

/// A toolpath's vertex buffer (§6 M14): two vertices per extrusion, each
/// carrying its layer's color.
fn path_vertices(toolpath: &dlv_doc::Toolpath) -> Vec<u8> {
    let last = toolpath.layer_count().saturating_sub(1).max(1) as f32;
    let ramp: Vec<[f32; 3]> = (0..toolpath.layer_count())
        .map(|i| layer_color(i as f32 / last))
        .collect();
    let mut out: Vec<u8> = Vec::with_capacity(toolpath.extrusions.len() * 48);
    for e in &toolpath.extrusions {
        let rgb = ramp
            .get(e.layer as usize)
            .copied()
            .unwrap_or([1.0, 1.0, 1.0]);
        for p in [e.a, e.b] {
            for v in p.iter().chain(rgb.iter()) {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
    out
}

/// **The layer ramp** (§6 M14): the bottom of the print is a deep blue and the
/// top is a warm yellow, walked through cyan and green in between.
///
/// Sampled in **oklch** rather than HSL, and that is the whole reason it reads
/// as a gradient instead of as a rainbow: HSL's hues are not equally bright —
/// its yellow is nearly white and its blue nearly black at the same nominal
/// lightness — so a hue sweep through it produces bands wherever the perceived
/// brightness lurches. oklch's lightness is perceptual, so a straight line
/// through it is a straight line to the eye, and a layer's color genuinely
/// says how high up the print it is.
///
/// The result is **linear** RGB, because the shader's last step is the sRGB
/// encode (`encode`) and this would otherwise be curved twice.
pub fn layer_color(t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    // Lightness climbs so that the top of a print is legible against the dark
    // background; the hue runs 275° → 95° the short way, through cyan.
    let l = 0.52 + 0.36 * t;
    let c = 0.15 + 0.02 * t;
    let h = (275.0 - 180.0 * t).to_radians();
    oklch_to_linear(l, c, h)
}

/// oklch → linear sRGB. Björn Ottosson's own matrices, written out for the
/// reason the matrix helpers below are: it is twelve constants, and a color
/// dependency for twelve constants is the kind of thing this project does not
/// do.
fn oklch_to_linear(l: f32, chroma: f32, hue: f32) -> [f32; 3] {
    // In `f64`, because the constants are quoted to ten places and rounding
    // them into `f32` literals would be writing down a different matrix.
    let (l, chroma, hue) = (l as f64, chroma as f64, hue as f64);
    let (a, b) = (chroma * hue.cos(), chroma * hue.sin());
    let l_ = l + 0.3963377774 * a + 0.2158037573 * b;
    let m_ = l - 0.1055613458 * a - 0.0638541728 * b;
    let s_ = l - 0.0894841775 * a - 1.2914855480 * b;
    let (l3, m3, s3) = (l_ * l_ * l_, m_ * m_ * m_, s_ * s_ * s_);
    [
        4.0767416621 * l3 - 3.3077115913 * m3 + 0.2309699292 * s3,
        -1.2684380046 * l3 + 2.6097574011 * m3 - 0.3413193965 * s3,
        -0.0041960863 * l3 - 0.7034186147 * m3 + 1.7076147010 * s3,
    ]
    .map(|v: f64| v.clamp(0.0, 1.0) as f32)
}

// ── Matrices ───────────────────────────────────────────────────────────────
//
// Column-major, which is what WGSL's `mat4x4<f32>` reads a buffer as. Written
// out rather than pulled in: this is four functions, and a linear-algebra
// dependency for four functions is the kind of thing this project does not do.

fn perspective(fov_y: f32, aspect: f32, near: f32, far: f32) -> [f32; 16] {
    let f = 1.0 / (fov_y / 2.0).tan();
    let mut m = [0.0f32; 16];
    m[0] = f / aspect;
    m[5] = f;
    // wgpu's clip space is z ∈ [0, 1], not OpenGL's [−1, 1].
    m[10] = far / (near - far);
    m[11] = -1.0;
    m[14] = near * far / (near - far);
    m
}

fn look_at(eye: [f32; 3], target: [f32; 3]) -> [f32; 16] {
    let forward = normalize(sub(target, eye));
    let right = normalize(cross(forward, [0.0, 0.0, 1.0]));
    let up = cross(right, forward);
    [
        right[0],
        up[0],
        -forward[0],
        0.0,
        right[1],
        up[1],
        -forward[1],
        0.0,
        right[2],
        up[2],
        -forward[2],
        0.0,
        -dot(right, eye),
        -dot(up, eye),
        dot(forward, eye),
        1.0,
    ]
}

fn mul(a: [f32; 16], b: [f32; 16]) -> [f32; 16] {
    let mut out = [0.0f32; 16];
    for col in 0..4 {
        for row in 0..4 {
            let mut sum = 0.0;
            for k in 0..4 {
                sum += a[k * 4 + row] * b[col * 4 + k];
            }
            out[col * 4 + row] = sum;
        }
    }
    out
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let len = dot(v, v).sqrt();
    if len <= f32::EPSILON {
        return [0.0, 0.0, 1.0];
    }
    [v[0] / len, v[1] / len, v[2] / len]
}

#[cfg(test)]
mod tests {
    use super::*;
    use dlv_doc::model;

    /// A binary STL of an axis-aligned box, written here rather than reached
    /// for: `dlv-doc`'s own builders are `pub(crate)`, and the twelve
    /// triangles of a cube are the whole of what these tests need a mesh for.
    fn cube_stl(size: f32, at: [f32; 3]) -> Vec<u8> {
        let (lo, hi) = (at, [at[0] + size, at[1] + size, at[2] + size]);
        let c = [
            [lo[0], lo[1], lo[2]],
            [hi[0], lo[1], lo[2]],
            [hi[0], hi[1], lo[2]],
            [lo[0], hi[1], lo[2]],
            [lo[0], lo[1], hi[2]],
            [hi[0], lo[1], hi[2]],
            [hi[0], hi[1], hi[2]],
            [lo[0], hi[1], hi[2]],
        ];
        const FACES: [[usize; 4]; 6] = [
            [0, 3, 2, 1],
            [4, 5, 6, 7],
            [0, 1, 5, 4],
            [2, 3, 7, 6],
            [0, 4, 7, 3],
            [1, 2, 6, 5],
        ];
        let mut tris: Vec<[[f32; 3]; 3]> = Vec::new();
        for f in FACES {
            tris.push([c[f[0]], c[f[1]], c[f[2]]]);
            tris.push([c[f[0]], c[f[2]], c[f[3]]]);
        }
        let mut out = vec![0u8; 80];
        out.extend_from_slice(&(tris.len() as u32).to_le_bytes());
        for tri in &tris {
            out.extend_from_slice(&[0u8; 12]);
            for v in tri {
                for a in v {
                    out.extend_from_slice(&a.to_le_bytes());
                }
            }
            out.extend_from_slice(&[0u8; 2]);
        }
        out
    }

    fn cube_mesh() -> Scene {
        Scene::Mesh(model::parse_stl(&cube_stl(20.0, [0.0; 3])).expect("stl"))
    }

    /// **The wireframe is the mesh's edges, each of them once.** A cube's
    /// twelve triangles have thirty-six corners between them and eighteen
    /// distinct edges — twelve of the box, six diagonals across its faces —
    /// and drawing the shared ones twice is what would make the interior read
    /// darker than the silhouette.
    #[test]
    fn the_wireframe_draws_every_edge_exactly_once() {
        let Scene::Mesh(mesh) = cube_mesh() else {
            panic!("a mesh");
        };
        let bytes = wire_vertices(&mesh);
        assert_eq!(bytes.len() % 16, 0, "the line layout is 16 bytes a vertex");
        let vertices = bytes.len() / 16;
        assert_eq!(vertices, 18 * 2, "18 edges, two vertices each");
        // …and the mode cycles the three ways round, back to where it started.
        let mut mode = Wire::default();
        assert_eq!(mode, Wire::Solid);
        assert!(mode.draws_surface() && !mode.draws_edges());
        mode = mode.next();
        assert_eq!(mode, Wire::Edges);
        assert!(!mode.draws_surface() && mode.draws_edges());
        mode = mode.next();
        assert_eq!(mode, Wire::Both);
        assert!(mode.draws_surface() && mode.draws_edges());
        assert_eq!(mode.next(), Wire::Solid);
    }

    /// The fit frames the model: the whole bounding sphere is in front of the
    /// camera and inside the field of view, whatever shape the window is.
    #[test]
    fn a_fit_puts_the_whole_model_in_frame() {
        let mesh = cube_mesh();
        for aspect in [875.0 / 600.0, 0.5, 3.0] {
            let orbit = Orbit::fit(&mesh, aspect);
            let (lo, hi) = mesh.bounds().expect("bounds");
            let radius =
                ((hi[0] - lo[0]).powi(2) + (hi[1] - lo[1]).powi(2) + (hi[2] - lo[2]).powi(2))
                    .sqrt()
                    / 2.0;
            // The half-angle the sphere subtends from the eye must fit inside
            // the narrower of the two half-fields.
            let subtended = (radius / orbit.distance).asin();
            let half_v = FOV_Y / 2.0;
            let half_h = (half_v.tan() * aspect).atan();
            assert!(
                subtended < half_v.min(half_h),
                "aspect {aspect}: {subtended} vs {}",
                half_v.min(half_h)
            );
            assert!(orbit.distance > radius, "the camera is outside the model");
        }
    }

    /// The elevation clamp is what stops the up vector flipping under the
    /// camera at the pole, and it holds however hard the drag pushes.
    #[test]
    fn the_elevation_never_reaches_the_pole() {
        let mut orbit = Orbit::default();
        for _ in 0..200 {
            orbit.orbit_by(0.0, 100.0);
        }
        assert!(orbit.elevation <= ELEVATION_LIMIT);
        for _ in 0..400 {
            orbit.orbit_by(0.0, -100.0);
        }
        assert!(orbit.elevation >= -ELEVATION_LIMIT);
        // …and the basis stays well-conditioned all the way to the clamp.
        let (right, up) = orbit.basis();
        assert!((dot(right, right) - 1.0).abs() < 1e-3);
        assert!((dot(up, up) - 1.0).abs() < 1e-3);
    }

    /// The dolly is exponential: the same notch is the same *proportion* of
    /// the distance wherever it is applied, which is the only rate that feels
    /// the same close up and far away.
    #[test]
    fn the_dolly_is_exponential_and_bounded() {
        let mesh = cube_mesh();
        let mut near = Orbit::fit(&mesh, 1.5);
        let mut far = Orbit::fit(&mesh, 1.5);
        far.distance *= 4.0;
        let (a0, b0) = (near.distance, far.distance);
        near.dolly(-100.0);
        far.dolly(-100.0);
        let (ra, rb) = (near.distance / a0, far.distance / b0);
        assert!((ra - rb).abs() < 1e-4, "{ra} vs {rb}");

        // …and it never reaches zero or runs away.
        let mut orbit = Orbit::fit(&mesh, 1.5);
        for _ in 0..500 {
            orbit.dolly(-1000.0);
        }
        assert!(orbit.distance > 0.0);
        for _ in 0..500 {
            orbit.dolly(1000.0);
        }
        assert!(orbit.distance.is_finite());
    }

    /// `0` puts back the framing *and* the angles — a re-frame that left the
    /// camera pointing at the underside would not be one.
    #[test]
    fn a_reframe_restores_the_opening_view() {
        let mesh = cube_mesh();
        let opened = Orbit::fit(&mesh, 1.4);
        let mut moved = opened;
        moved.orbit_by(300.0, 120.0);
        moved.dolly(-400.0);
        moved.pan_by(80.0, -40.0, 600.0);
        assert_ne!(moved, opened);
        moved.reframe();
        assert_eq!(moved, opened);
    }

    /// A pan moves the target across the screen, and a pan of the same number
    /// of points moves it further when the camera is further away — which is
    /// what "the model follows the hand" means.
    #[test]
    fn a_pan_follows_the_hand_at_any_distance() {
        let mesh = cube_mesh();
        let mut near = Orbit::fit(&mesh, 1.4);
        let mut far = near;
        far.distance *= 3.0;
        let before = near.target;
        near.pan_by(100.0, 0.0, 600.0);
        far.pan_by(100.0, 0.0, 600.0);
        let moved_near = dot(sub(near.target, before), sub(near.target, before)).sqrt();
        let moved_far = dot(sub(far.target, before), sub(far.target, before)).sqrt();
        assert!(moved_near > 0.0);
        assert!(
            (moved_far / moved_near - 3.0).abs() < 0.01,
            "{moved_far} {moved_near}"
        );
    }

    /// The projection is wgpu's, not OpenGL's: a point at the near plane lands
    /// at z = 0 in clip space and one at the far plane at z = w.
    #[test]
    fn the_projection_maps_depth_into_zero_to_one() {
        let m = perspective(FOV_Y, 1.5, 1.0, 100.0);
        let at = |z: f32| {
            let v = [0.0f32, 0.0, z, 1.0];
            let mut out = [0.0f32; 4];
            for row in 0..4 {
                for k in 0..4 {
                    out[row] += m[k * 4 + row] * v[k];
                }
            }
            out[2] / out[3]
        };
        // Looking down −z, so the planes are at −near and −far.
        assert!(at(-1.0).abs() < 1e-4, "{}", at(-1.0));
        assert!((at(-100.0) - 1.0).abs() < 1e-4, "{}", at(-100.0));
    }

    /// §6 M14: the plane is a fraction of the part, so the same drag crosses a
    /// bushing and a bracket — and its two ends are "all of it" and "none of
    /// it" exactly.
    #[test]
    fn the_section_plane_is_a_fraction_of_the_part_on_whichever_axis() {
        let bounds = ([10.0, -4.0, 0.0], [30.0, 6.0, 8.0]);
        assert_eq!(Section::default().plane(bounds), [0.0; 4], "nothing is cut");
        for (axis, index, lo, hi) in [
            (Axis::X, 0usize, 10.0, 30.0),
            (Axis::Y, 1, -4.0, 6.0),
            (Axis::Z, 2, 0.0, 8.0),
        ] {
            let mid = Section {
                axis: Some(axis),
                t: 0.5,
                flipped: false,
            }
            .plane(bounds);
            assert_eq!(mid[index], 1.0, "the normal is the axis");
            assert!((mid[3] - (lo + hi) / 2.0).abs() < 1e-4, "{mid:?}");
            let all = Section {
                axis: Some(axis),
                t: 1.0,
                flipped: false,
            }
            .plane(bounds);
            assert!((all[3] - hi).abs() < 1e-4);
            let none = Section {
                axis: Some(axis),
                t: 0.0,
                flipped: false,
            }
            .plane(bounds);
            assert!((none[3] - lo).abs() < 1e-4);
        }
        // Out of range is clamped rather than wrapped: there is nothing past
        // the end of a part to look at.
        let past = Section {
            axis: Some(Axis::X),
            t: 4.0,
            flipped: false,
        }
        .plane(bounds);
        assert!((past[3] - 30.0).abs() < 1e-4);
    }

    /// **The plane follows the pointer, from any angle and on any axis.**
    ///
    /// The hands-on review found the `Ctrl`-drag inverted. This is the reason
    /// pinned as a fact about the camera rather than about a sign: at the
    /// opening three-quarter view the model's +x runs right and *down* the
    /// window while +z runs straight up, so a rule made of `dy` alone had to be
    /// wrong for one of them. Every direction below is read off
    /// [`Orbit::screen_normal`], which is what `drag_section` now moves along.
    #[test]
    fn a_world_axis_points_somewhere_on_the_screen_and_the_drag_follows_it() {
        let orbit = Orbit::default();
        let dir = |a| orbit.screen_normal(a).expect("not edge-on").0;
        // The opening view: +x to the right and *downwards*, +y right and up,
        // +z straight up. The old rule moved all three with `dy` alone.
        let x = dir(Axis::X);
        assert!(x.0 > 0.5 && x.1 > 0.1, "+x runs right and down: {x:?}");
        let y = dir(Axis::Y);
        assert!(y.0 > 0.3 && y.1 < -0.1, "+y runs right and up: {y:?}");
        let z = dir(Axis::Z);
        assert!(z.1 < -0.99, "+z is the one honestly vertical axis: {z:?}");

        // Turn the model and the screen directions turn with it, which is the
        // whole point and is what no fixed sign can do. A quarter turn flips
        // +x's *vertical* sense — the very thing a `dy`-only rule got wrong —
        // and a half turn sends it across the window.
        let mut quarter = Orbit::default();
        quarter.orbit_by(std::f32::consts::FRAC_PI_2 / ORBIT_RATE, 0.0);
        let qx = quarter.screen_normal(Axis::X).expect("not edge-on").0;
        assert!(qx.1 < -0.1, "+x now runs up the window: {qx:?}");
        assert!(qx.1 * x.1 < 0.0, "…which is the opposite of {x:?}");
        let mut half = Orbit::default();
        half.orbit_by(std::f32::consts::PI / ORBIT_RATE, 0.0);
        let hx = half.screen_normal(Axis::X).expect("not edge-on").0;
        assert!(hx.0 < -0.5, "+x has swung to the left: {hx:?}");

        // Looking straight down the x axis it has no screen direction at all,
        // and the drag refuses rather than leaping.
        let end_on = Orbit {
            azimuth: 0.0,
            elevation: 0.0,
            ..Orbit::default()
        };
        assert!(end_on.screen_normal(Axis::X).is_none());
        assert!(end_on.screen_normal(Axis::Y).is_some());
        assert!(end_on.screen_normal(Axis::Z).is_some());

        // The foreshortening is a real number and not a fudge: an axis lying in
        // the screen plane projects at full length, and one leaning away from
        // the viewer projects short — which is exactly the factor a plane has to
        // move further in the scene by to stay under the hand.
        let (_, flat) = end_on.screen_normal(Axis::Z).expect("z is upright");
        assert!((flat - 1.0).abs() < 1e-4, "{flat}");
        let (_, lean) = orbit.screen_normal(Axis::X).expect("not edge-on");
        assert!(lean < 0.95 && lean > 0.5, "{lean}");
    }

    /// And the arithmetic that turns that direction into a move: a drag *along*
    /// the projected normal pushes the plane forward, the opposite drag pulls it
    /// back, and a drag across it does nothing at all.
    #[test]
    fn dragging_along_the_projected_normal_is_the_only_thing_that_moves_the_plane() {
        // A 20 mm cube, framed in a 875 × 600 window: the fit is the diagonal
        // radius through the vertical field of view, times the margin.
        let span = 20.0f32;
        let radius = (3.0 * (span / 2.0).powi(2)).sqrt();
        let orbit = Orbit {
            distance: radius / (FOV_Y / 2.0).tan() * FIT_MARGIN,
            ..Orbit::default()
        };
        let mm = orbit.mm_per_point(600.0);
        let step = |axis: Axis, dx: f32, dy: f32| -> f32 {
            let ((ux, uy), fore) = orbit.screen_normal(axis).expect("not edge-on");
            (dx * ux + dy * uy) * mm / (fore * span)
        };
        for axis in [Axis::X, Axis::Y, Axis::Z] {
            let ((ux, uy), _) = orbit.screen_normal(axis).expect("not edge-on");
            // 100 points along the way the normal points on screen.
            let forward = step(axis, ux * 100.0, uy * 100.0);
            assert!(forward > 0.0, "{axis:?} did not follow the pointer");
            assert!((step(axis, -ux * 100.0, -uy * 100.0) + forward).abs() < 1e-6);
            // Across it: the plane has no business moving.
            assert!(step(axis, -uy * 100.0, ux * 100.0).abs() < 1e-6, "{axis:?}");
        }
        // **The rate is still a hand's rate**, on every axis: a framed part
        // takes a couple of hundred points of drag to cross, which is what M14
        // spelled as a constant and is now a consequence of the camera. The
        // three axes differ a little, and honestly so — a plane leaning away
        // from the viewer covers the part in less screen distance because that
        // is what the part looks like from here.
        for axis in [Axis::X, Axis::Y, Axis::Z] {
            let ((ux, uy), _) = orbit.screen_normal(axis).expect("not edge-on");
            let per_point = step(axis, ux, uy);
            let crossing = 1.0 / per_point;
            assert!(
                (150.0..=400.0).contains(&crossing),
                "{axis:?} crosses in {crossing} points"
            );
        }
        // And a part ten times the size is the same gesture, because the fit
        // put the camera ten times further away.
        let big = 200.0f32;
        let far = Orbit {
            distance: (3.0 * (big / 2.0).powi(2)).sqrt() / (FOV_Y / 2.0).tan() * FIT_MARGIN,
            ..Orbit::default()
        };
        let ((ux, uy), fore) = far.screen_normal(Axis::X).expect("not edge-on");
        let crossing = (fore * big) / (far.mm_per_point(600.0) * (ux * ux + uy * uy));
        assert!((150.0..=400.0).contains(&crossing), "{crossing}");
    }

    /// The whole of what the cut *does* is this predicate, which is the one
    /// line the two fragment shaders run: keep what is on the near side.
    #[test]
    fn the_cut_keeps_one_side_of_the_plane_and_discards_the_other() {
        let bounds = ([0.0, 0.0, 0.0], [20.0, 20.0, 20.0]);
        let plane = Section {
            axis: Some(Axis::X),
            t: 0.5,
            flipped: false,
        }
        .plane(bounds);
        let kept = |p: [f32; 3]| plane[0] * p[0] + plane[1] * p[1] + plane[2] * p[2] <= plane[3];
        assert!(kept([4.0, 10.0, 10.0]), "in front of the plane");
        assert!(!kept([16.0, 10.0, 10.0]), "behind it");
        // And with no plane at all the predicate is never even asked — a zero
        // normal is the shader's own early out.
        assert_eq!(Section::default().plane(bounds)[0..3], [0.0; 3]);
    }

    /// **`W` keeps the other half of the same plane** (2026-08-08): the plane
    /// does not move, the predicate answers the opposite of what it answered,
    /// and the normal is still a unit vector so the shader's "is anything cut"
    /// test is untouched.
    #[test]
    fn a_flip_keeps_the_other_half_of_the_very_same_plane() {
        let bounds = ([0.0, 0.0, 0.0], [20.0, 20.0, 20.0]);
        let at = |flipped| {
            Section {
                axis: Some(Axis::X),
                t: 0.35,
                flipped,
            }
            .plane(bounds)
        };
        let (front, back) = (at(false), at(true));
        let kept = |plane: [f32; 4], p: [f32; 3]| {
            plane[0] * p[0] + plane[1] * p[1] + plane[2] * p[2] <= plane[3]
        };
        for p in [[2.0, 5.0, 5.0], [6.0, 1.0, 19.0], [18.0, 9.0, 3.0]] {
            assert_ne!(kept(front, p), kept(back, p), "{p:?} changed sides");
        }
        // The plane itself is in the same place: the negation is of the whole
        // vector, so the surface `dot(n, p) == offset` is the same surface —
        // and `position` (which the amber outline is drawn at) never moves.
        assert_eq!(back, [-front[0], -front[1], -front[2], -front[3]]);
        let s = Section {
            axis: Some(Axis::X),
            t: 0.35,
            flipped: true,
        };
        assert_eq!(
            s.position(bounds),
            Section {
                flipped: false,
                ..s
            }
            .position(bounds)
        );
        assert!((s.position(bounds).expect("a cut is somewhere") - 7.0).abs() < 1e-4);
        assert_eq!(Section::default().position(bounds), None, "nothing is cut");
        // A unit normal either way, which is what the shader tests for.
        for plane in [front, back] {
            let len = plane[0] * plane[0] + plane[1] * plane[1] + plane[2] * plane[2];
            assert!((len - 1.0).abs() < 1e-6, "{plane:?}");
        }
    }

    /// The state `w` and `W` walk between: `w` cycles x → y → z → off carrying
    /// the side with it, `W` flips it in place and starts a flipped cut from
    /// nothing, and putting the plane away forgets which side you were on.
    #[test]
    fn w_cycles_the_axis_and_shift_w_flips_the_side() {
        // The transitions themselves, without a GPU in the way:
        // `cycle_section` and `flip_section` are these plus one upload.
        let cycle = Section::cycle;
        let flip = Section::flip;

        let mut s = Section::default();
        // `W` from nothing starts a cut on the first axis, flipped — the key is
        // never a key that does nothing.
        flip(&mut s);
        assert_eq!(
            s,
            Section {
                axis: Some(Axis::X),
                t: 0.5,
                flipped: true
            }
        );
        // …and again puts it back, without touching the axis or the position.
        s.t = 0.8;
        flip(&mut s);
        assert_eq!(
            s,
            Section {
                axis: Some(Axis::X),
                t: 0.8,
                flipped: false
            }
        );
        flip(&mut s);
        assert!(s.flipped);

        // `w` walks the axes and **keeps the side**: otherwise it would
        // silently undo the `W` just pressed.
        cycle(&mut s);
        assert_eq!(
            s,
            Section {
                axis: Some(Axis::Y),
                t: 0.5,
                flipped: true
            }
        );
        cycle(&mut s);
        assert_eq!(s.axis, Some(Axis::Z));
        assert!(s.flipped, "still looking from the same side");
        // …and `w` to *off* forgets it, so the next cut starts on the default
        // side at the default place exactly as `t` does.
        cycle(&mut s);
        assert_eq!(s.axis, None, "nothing is cut");
        assert!(!s.flipped, "and no side is remembered");
        cycle(&mut s);
        assert_eq!(
            s,
            Section {
                axis: Some(Axis::X),
                t: 0.5,
                flipped: false
            }
        );
    }

    /// §6 M14's ramp: the bottom of a print is dark and the top is bright, the
    /// climb is monotone (which is the whole reason it is sampled in oklch),
    /// and every rung is a color a screen can show.
    #[test]
    fn the_layer_ramp_climbs_without_a_band_in_it() {
        let luma = |c: [f32; 3]| 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
        let mut last = -1.0;
        for i in 0..=40 {
            let c = layer_color(i as f32 / 40.0);
            for v in c {
                assert!((0.0..=1.0).contains(&v), "{c:?} is off the screen");
            }
            let l = luma(c);
            assert!(l > last, "the ramp goes back down at {i}: {l} after {last}");
            last = l;
        }
        // The ends are genuinely far apart — a gradient nobody can see is not
        // one — and the bottom is the blue end.
        let (bottom, top) = (layer_color(0.0), layer_color(1.0));
        assert!(luma(top) - luma(bottom) > 0.3, "{bottom:?} {top:?}");
        assert!(bottom[2] > bottom[0], "the first layer is blue");
        assert!(top[0] > top[2], "the last one is warm");
    }

    /// A toolpath goes up as two vertices a segment, each carrying its own
    /// layer's color — and two segments on different layers are different
    /// colors, which is the gradient being a gradient.
    #[test]
    fn a_toolpath_uploads_two_colored_vertices_per_extrusion() {
        let toolpath =
            dlv_doc::gcode::parse("M83\nG90\nG1 Z0.2\nG1 X10 E1\nG1 Y10 E1\nG1 Z0.4\nG1 X0 E1\n");
        assert_eq!(toolpath.extrusions.len(), 3);
        let bytes = path_vertices(&toolpath);
        assert_eq!(bytes.len(), 3 * 2 * 24, "two 24-byte vertices a segment");
        let color_at = |vertex: usize| {
            let at = vertex * 24 + 12;
            [0, 1, 2].map(|i| {
                f32::from_le_bytes([
                    bytes[at + i * 4],
                    bytes[at + i * 4 + 1],
                    bytes[at + i * 4 + 2],
                    bytes[at + i * 4 + 3],
                ])
            })
        };
        assert_eq!(color_at(0), color_at(1), "both ends of one segment");
        assert_ne!(color_at(0), color_at(4), "two layers, two colors");
    }

    /// **One reveal, two callers.** The screen and the print export both ask
    /// what a print half-drawn looks like, and they ask the same function —
    /// which is what stops an exported print from being a different animation
    /// from the one the transport scrubs (2026-08-08).
    #[test]
    fn the_reveal_at_a_microsecond_is_the_one_the_screen_draws() {
        let toolpath = dlv_doc::gcode::parse(
            "M83
G90
G21
             G1 Z0.2
G1 X0 Y0
G1 X20 Y0 E1 F1200
             G1 Z0.4
G1 X0 Y0
G1 X20 Y0 E1 F1200
",
        );
        let total = toolpath.total_us();
        // An empty plate at zero: nothing complete and nothing in flight, so
        // the pass draws the plate and nothing else (2026-08-08 — before the
        // ghost was removed this frame was the whole path, faintly).
        let start = Reveal::at_us(&toolpath, 0);
        assert_eq!(start.complete, 0);
        assert!(start.partial.is_none());
        // Half way through the first move, there is a move in flight.
        let mid = Reveal::at_us(&toolpath, total / 4);
        assert_eq!(mid.complete, 0);
        assert!(mid.partial.is_some());
        // …and at the end the whole path is down.
        let end = Reveal::at_us(&toolpath, total);
        assert_eq!(end.complete, toolpath.extrusions.len() as u32);
        assert!(end.partial.is_none());
        // `of` is what both of them are made of, and it agrees.
        let (complete, fraction) = toolpath.at_us(total / 4);
        assert_eq!(Reveal::of(&toolpath, complete, fraction), mid);
    }

    /// **The move in flight** (the review's third item): two vertices, the
    /// second of them wherever the nozzle has got to along the segment. It is
    /// what turns a reveal into a printer rather than a slideshow.
    #[test]
    fn the_move_in_flight_stops_where_the_nozzle_is() {
        let e = dlv_doc::gcode::Extrusion {
            a: [10.0, 20.0, 0.5],
            b: [30.0, 20.0, 0.5],
            layer: 0,
            feed_mm_s: 30.0,
        };
        let rgb = [0.2, 0.4, 0.9];
        let half = partial_vertices(&e, 0.5, rgb);
        assert_eq!(&half[0..3], &e.a, "it starts where the move starts");
        assert_eq!(&half[6..9], &[20.0, 20.0, 0.5], "halfway along");
        assert_eq!(&half[3..6], &rgb);
        assert_eq!(&half[9..12], &rgb, "both ends are the layer's color");
        // The ends, and anything past them.
        assert_eq!(&partial_vertices(&e, 0.0, rgb)[6..9], &e.a);
        assert_eq!(&partial_vertices(&e, 1.0, rgb)[6..9], &e.b);
        assert_eq!(&partial_vertices(&e, 9.0, rgb)[6..9], &e.b);
        assert_eq!(&partial_vertices(&e, -1.0, rgb)[6..9], &e.a);
        // The bytes go out in the path pipeline's own layout.
        assert_eq!(partial_bytes(&half).len(), PARTIAL_BYTES);
        assert_eq!(&partial_bytes(&half)[0..4], &10.0f32.to_le_bytes());

        // The cache key notices the tip moving, which is what asks for the next
        // frame during a playback — and notices nothing when nothing changed.
        let a = Reveal {
            complete: 12,
            partial: Some(half),
        };
        let b = Reveal {
            complete: 12,
            partial: Some(partial_vertices(&e, 0.75, rgb)),
        };
        assert_eq!(Reveal::key(Some(&a)), Reveal::key(Some(&a)));
        assert_ne!(Reveal::key(Some(&a)), Reveal::key(Some(&b)));
        assert_ne!(Reveal::key(Some(&a)), Reveal::key(None));
        assert_ne!(
            Reveal::key(Some(&a)),
            Reveal::key(Some(&Reveal {
                complete: 13,
                partial: Some(half)
            }))
        );
    }

    /// The plate follows the part rather than the origin, and its lines stay
    /// on the 10 mm lattice.
    #[test]
    fn the_plate_is_centered_on_the_part_and_snapped_to_the_lattice() {
        let far = model::parse_stl(&cube_stl(20.0, [403.0, -97.0, 0.0])).expect("stl");
        let lines = plate_lines(far.bounds().expect("bounds"));
        let xs: Vec<f32> = lines.iter().map(|v| v.pos[0]).collect();
        let lo = xs.iter().cloned().fold(f32::INFINITY, f32::min);
        let hi = xs.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
        // The part's own x center is 413; snapped to the lattice that is 410.
        assert!((lo - (410.0 - PLATE_MM / 2.0)).abs() < 0.01, "{lo}");
        assert!((hi - (410.0 + PLATE_MM / 2.0)).abs() < 0.01, "{hi}");
        for v in &lines {
            assert!((v.pos[0] / GRID_MM).fract().abs() < 1e-3 || v.pos[0].abs() > 1e6);
            assert_eq!(v.pos[2], 0.0, "the plate is at z = 0");
        }
    }

    /// **The plate grows to fit** (the review's sixth item). Everything that
    /// fits on 220 mm gets 220 mm; anything bigger gets whole 10 mm cells until
    /// the part is on the bed with a clear cell all round, so nothing the viewer
    /// ever draws looks like a print hanging over the edge.
    #[test]
    fn a_part_bigger_than_the_bed_gets_a_bigger_bed() {
        // The extent of the plate a set of bounds produces, read off the
        // vertices — the same numbers the picture is made of.
        let extent = |bounds: ([f32; 3], [f32; 3])| {
            let lines = plate_lines(bounds);
            let f = |axis: usize| {
                let vs: Vec<f32> = lines.iter().map(|v| v.pos[axis]).collect();
                (
                    vs.iter().cloned().fold(f32::INFINITY, f32::min),
                    vs.iter().cloned().fold(f32::NEG_INFINITY, f32::max),
                )
            };
            (f(0), f(1))
        };

        // A 20 mm cube on the origin: the 220 mm bed, unchanged since M11.
        let ((x0, x1), (y0, y1)) = extent(([-10.0, -10.0, 0.0], [10.0, 10.0, 20.0]));
        assert_eq!((x0, x1), (-110.0, 110.0));
        assert_eq!((y0, y1), (-110.0, 110.0));

        // A 300 × 120 mm bracket: the plate grows, stays square, and clears the
        // part by at least one whole cell on every side.
        let bounds = ([-150.0, -60.0, 0.0], [150.0, 60.0, 12.0]);
        let ((x0, x1), (y0, y1)) = extent(bounds);
        assert_eq!((x0, x1), (-160.0, 160.0), "one clear cell past 150 mm");
        assert_eq!((y0, y1), (-160.0, 160.0), "and square with it");
        assert!(x0 < bounds.0[0] && x1 > bounds.1[0]);
        assert!(y0 < bounds.0[1] && y1 > bounds.1[1]);

        // A print at the *absolute* coordinates a slicer wrote — x ∈ [50, 480],
        // y ∈ [20, 200], which is a real bed's frame and not a centered one. The
        // plate is centered under the print, as it has been since M11: the
        // alternative is a bed drawn round an origin the part is nowhere near.
        let bounds = ([50.0, 20.0, 0.0], [480.0, 200.0, 30.0]);
        let ((x0, x1), (y0, y1)) = extent(bounds);
        assert!(x0 <= 50.0 - GRID_MM && x1 >= 480.0 + GRID_MM, "{x0} {x1}");
        assert!(y0 <= 20.0 - GRID_MM && y1 >= 200.0 + GRID_MM, "{y0} {y1}");
        let center = (x0 + x1) / 2.0;
        assert!(
            (center - 265.0).abs() <= GRID_MM / 2.0,
            "centered on the print at {center}"
        );
        assert!((x1 - x0 - (y1 - y0)).abs() < 0.01, "still square");

        // Every line is still on the lattice, whatever size the plate came out.
        for v in plate_lines(bounds) {
            assert!(((v.pos[0] - center) / GRID_MM).fract().abs() < 1e-3);
        }

        // And a file with nonsense in its bounds does not ask for a hundred
        // thousand lines.
        assert_eq!(
            plate_half(([0.0; 3], [1e9, 1e9, 1e9]), (0.0, 0.0)),
            MAX_PLATE_MM / 2.0
        );
        assert_eq!(
            plate_half(([f32::NAN; 3], [f32::NAN; 3]), (0.0, 0.0)),
            PLATE_MM / 2.0
        );
    }
}
