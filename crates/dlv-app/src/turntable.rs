//! The turntable export (§6 M14): one full turn of a model, written as a file.
//!
//! **It is the M11 export in a loop, and that is the whole design.** §6 M11's
//! handoff named `ModelView::render_scaled` as the primitive this milestone
//! needed, and it was right: a 360° sweep is the same offscreen pass run once
//! per frame with the azimuth advanced, read back as RGBA and piped straight
//! into ffmpeg. The picture on screen, the picture `s` writes and every frame
//! of the turntable come out of the same forty lines in `mesh.rs`.
//!
//! **One encoder path for all four formats.** §6 M14 asks for webm/mp4/webp/gif
//! "through the existing animation/video encoders", and the existing *video*
//! encoder is the one that fits: `videoexport`'s rawvideo pipe already streams
//! frames to ffmpeg without ever holding more than one, which matters here
//! because the frames are made rather than decoded — a 4 s turn at 30 fps is
//! 120 of them, and holding them all the way `animsave` does would be a
//! gigabyte at window resolution. gif and webp therefore go through ffmpeg's
//! own `palettegen`/`paletteuse` and `libwebp_anim` rather than through
//! `animsave`'s in-memory encoders, which is a **deviation** and is recorded in
//! §10: the in-process gif encoder needs every frame at once, and this pipeline
//! deliberately never has them.
//!
//! **A turn is a loop, so the last frame is not the first one.** Frame `i` of
//! `n` is at `360° × i / n`, which means frame `n` would be frame 0 again — so
//! it is never rendered, and the file loops seamlessly by construction.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dlv_doc::edit::EditDoc;
use dlv_doc::model::Scene;
use egui_wgpu::wgpu;

use crate::mesh::{ModelRenderer, Orbit, Section};
use crate::videoexport::{Progress, CANCELLED};

/// **What moves** (2026-08-08, decided with Brian): the two animations a model
/// file can be exported as.
///
/// They are complements, and the row says so in two words. A **turntable**
/// moves the camera and holds the object still — one full 360° at the
/// elevation you composed (§6 M14). A **print** holds the camera still and
/// moves *time*: the toolpath draws itself in the order the printer will lay
/// it down, from an empty plate to the finished part, which is the reveal the
/// transport scrubs (2026-08-08's review, item 3) written to a file.
///
/// **Only a toolpath has one.** A mesh has no print order — an STL is a
/// surface, not a sequence — so the row is *absent* on one rather than
/// disabled, which is M9's rule about controls that cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Motion {
    #[default]
    Turntable,
    Print,
}

/// **How long the finished part is held before the loop starts again**, in
/// seconds (a print export only).
///
/// A reveal ends on the frame the last move lands, and a file that loops from
/// there flashes: the eye never gets to see the thing that was being built.
/// Half a second is the shortest hold that reads as an ending rather than as a
/// stutter — ten frames of a 20 fps gif, fifteen of a 30 fps webm — and it is
/// *inside* the duration the row asks for rather than added to it, so a 4 s
/// print is a 4 s file.
const HOLD_S: f32 = 0.5;

/// What a turntable is written as (§6 M14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnFormat {
    Webm,
    Mp4,
    Gif,
    Webp,
}

/// The durations the card offers (§6 M14, extended 2026-08-08), in seconds.
///
/// It is the house's doubling ladder — 1, 2, 4, 8 — rounded at the top to the
/// two lengths anybody actually says out loud: a **quarter of a minute** and
/// **half** of one. 16 and 32 are what a strict doubling would put there, and
/// nobody has ever asked for a thirty-two second turn. One second is a glance,
/// four is the one you keep, eight reads a part's overhangs, and the two long
/// rungs are for a print you want to *watch* rather than check.
pub const DURATIONS: [u32; 6] = [1, 2, 4, 8, 15, 30];
/// Four seconds, per §6 M14.
pub const DURATION_DEFAULT_ROW: usize = 2;

/// **The last rung a picture format may reach** (2026-08-08).
///
/// The quality row's grammar, applied to time: one ladder, and each format takes
/// the slice it can honestly hold. gif and webp keep every frame whole, so their
/// length is bounded by the same thing [`MAX_PX_PICTURE`] is bounded by —
/// `dlv_doc::animated::FRAME_BUDGET_BYTES`, which is what *this* viewer will
/// hold when you open the file again. Eight seconds at 20 fps is 160 frames and
/// fits at the picture cap; thirty is 600 and does not, and a rung that writes a
/// file the app truncates on reopen is a rung that lies. The two video
/// containers have interframe coding and reach every rung.
pub const DURATION_PICTURE_LAST_ROW: usize = 3;

/// The longest edge a turntable is rendered at, per format.
///
/// The frames are made at the view's own pixel size — which is what makes the
/// marks land where they are on screen — and on a 4K window that is a 3840-wide
/// gif nobody wants. Past this the whole render is scaled down together, marks
/// included, so what comes out is the same picture at a size a file can be.
///
/// **The picture formats stop earlier**, and one number says why: a gif keeps
/// every frame whole, so a 4 s turn at 1280 is seven megabytes and a
/// full-window one is more than this viewer's own animation budget will hold
/// when you open it again. A video container has interframe coding and no such
/// problem.
pub const MAX_PX: u32 = 1280;
pub const MAX_PX_PICTURE: u32 = 720;

impl TurnFormat {
    pub fn ext(self) -> &'static str {
        match self {
            TurnFormat::Webm => "webm",
            TurnFormat::Mp4 => "mp4",
            TurnFormat::Gif => "gif",
            TurnFormat::Webp => "webp",
        }
    }

    /// **The frame rate, decided here and recorded** (§6 M14 leaves it to this
    /// milestone).
    ///
    /// 30 for the two video containers, which is the rate everything else that
    /// plays a video expects. **20 for gif and webp**, and the reason is the
    /// format rather than taste: a GIF stores its delay in *centiseconds*, so
    /// 20 fps is exactly 5 of them and 30 fps is 3.33 — a rate no gif can hold,
    /// which every player then rounds its own way. Twenty is the fastest rate a
    /// gif can keep honestly, and a turntable at 20 fps is smooth.
    pub fn fps(self) -> u32 {
        match self {
            TurnFormat::Webm | TurnFormat::Mp4 => 30,
            TurnFormat::Gif | TurnFormat::Webp => 20,
        }
    }

    /// How many rungs of [`DURATIONS`] this format reaches — the quality row's
    /// "each format takes the slice its codec can reach", said about time. See
    /// [`DURATION_PICTURE_LAST_ROW`].
    pub fn duration_rungs(self) -> usize {
        match self {
            TurnFormat::Webm | TurnFormat::Mp4 => DURATIONS.len(),
            TurnFormat::Gif | TurnFormat::Webp => DURATION_PICTURE_LAST_ROW + 1,
        }
    }

    /// What the format row says this one costs.
    pub fn note(self) -> String {
        match self {
            TurnFormat::Webm => format!("VP9 · {} fps", self.fps()),
            TurnFormat::Mp4 => format!("H.264 · {} fps", self.fps()),
            TurnFormat::Gif => format!("256 colours · {} fps", self.fps()),
            TurnFormat::Webp => format!("keeps alpha · {} fps", self.fps()),
        }
    }

    /// The longest edge this format is rendered at.
    pub fn max_px(self) -> u32 {
        match self {
            TurnFormat::Webm | TurnFormat::Mp4 => MAX_PX,
            TurnFormat::Gif | TurnFormat::Webp => MAX_PX_PICTURE,
        }
    }

    /// The muxer, named explicitly: the engine writes to a `.part` path, so
    /// ffmpeg cannot infer the format from the extension.
    fn muxer(self) -> &'static str {
        match self {
            TurnFormat::Webm => "webm",
            TurnFormat::Mp4 => "mp4",
            TurnFormat::Gif => "gif",
            TurnFormat::Webp => "webp",
        }
    }

    pub fn from_label(name: &str) -> Option<TurnFormat> {
        match name {
            "webm" => Some(TurnFormat::Webm),
            "mp4" => Some(TurnFormat::Mp4),
            "gif" => Some(TurnFormat::Gif),
            "webp" => Some(TurnFormat::Webp),
            _ => None,
        }
    }
}

/// One turntable save, fully described — built on the event loop and handed to
/// the worker as a value, so orbiting on while it runs cannot change what is
/// being written.
pub struct Plan {
    pub dest: PathBuf,
    pub scene: Arc<Scene>,
    /// The camera the turn starts from: its elevation and distance are held and
    /// only the azimuth moves, which is what "one full 360° orbit at the
    /// current elevation" means.
    pub orbit: Orbit,
    pub section: Section,
    /// How much of a toolpath is drawn (the review's third item). A turn taken
    /// while a print is half-revealed is a turn of the print **as it stands**,
    /// which is the same rule the still export follows: what is photographed is
    /// what was on screen, and an export that quietly finished the print would
    /// not be the shot anybody composed.
    pub reveal: Option<crate::mesh::Reveal>,
    /// Solid, wireframe or both — copied from the view for the same reason the
    /// section and the reveal are: what is exported is what was on screen.
    pub wire: crate::mesh::Wire,
    pub size: (u32, u32),
    pub seconds: u32,
    pub format: TurnFormat,
    /// Which of the two animations this is (see [`Motion`]). A print ignores
    /// [`Plan::reveal`] and walks the whole clock instead: what is being
    /// exported *is* the drawing-on, so where the scrub happened to be left is
    /// not what it starts from.
    pub motion: Motion,
    /// The marks, already scaled to the render size. **They ride the turntable
    /// and stay put** — see [`run`].
    pub edit: EditDoc,
}

impl Plan {
    pub fn frames(&self) -> u32 {
        (self.seconds * self.format.fps()).max(1)
    }

    /// How many frames at the end are the finished part, held (see [`HOLD_S`]).
    /// Zero for a turntable, which has no ending to hold: it is a loop.
    pub fn hold_frames(&self) -> u32 {
        match self.motion {
            Motion::Turntable => 0,
            // Never the whole file, however short the duration is asked to be.
            Motion::Print => {
                ((self.format.fps() as f32 * HOLD_S) as u32).min(self.frames().saturating_sub(1))
            }
        }
    }

    /// The frames the print is actually drawn over — everything but the hold.
    pub fn sweep_frames(&self) -> u32 {
        self.frames().saturating_sub(self.hold_frames()).max(1)
    }

    /// **Where the print's clock is on frame `i`**, in microseconds.
    ///
    /// The whole print is compressed into the duration the row asks for, which
    /// is the obvious reading of a ladder that says 2/4/8 seconds next to a
    /// file that takes an hour — and it is the same compression `k` plays a
    /// print at (`print::fit_rate`), stated as a length rather than as a rate.
    /// Frame 0 is the empty plate and the last frame of the sweep is the
    /// finished part; the hold repeats that last one.
    ///
    /// **Frame 0 is now bare, and deliberately** (2026-08-08): while the reveal
    /// carried a ghost it was the whole toolpath drawn faintly, so the first
    /// frame of an exported print already showed the part. With the ghost gone
    /// it is the build plate and nothing on it — a print starting from an empty
    /// bed, which is what the motion is a picture of.
    pub fn print_us(&self, i: u32, duration_us: i64) -> i64 {
        let sweep = self.sweep_frames();
        let last = sweep.saturating_sub(1).max(1);
        let t = (i.min(sweep - 1)) as f64 / last as f64;
        (duration_us as f64 * t) as i64
    }
}

/// The ffmpeg argument list for a turntable: RGBA rawvideo on stdin at the
/// format's own rate, and a codec that loops forever.
pub fn args(plan: &Plan, dest: &Path) -> Vec<String> {
    let mut a: Vec<String> = ["-y", "-v", "error", "-nostats"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let (w, h) = plan.size;
    a.extend(
        ["-f", "rawvideo", "-pix_fmt", "rgba"]
            .iter()
            .map(|s| s.to_string()),
    );
    a.push("-s".into());
    a.push(format!("{w}x{h}"));
    a.push("-framerate".into());
    a.push(plan.format.fps().to_string());
    a.extend(["-i", "pipe:0"].iter().map(|s| s.to_string()));
    match plan.format {
        // The clip card's own encoder settings, at each container's default
        // constant quality — a turntable is a short synthetic clip and there is
        // nothing about it that wants a different opinion (§6 M14 offers no
        // quality row, for that reason).
        TurnFormat::Webm => a.extend(crate::videoexport::Container::Webm.turntable_codec_args()),
        TurnFormat::Mp4 => {
            a.extend(crate::videoexport::Container::Mp4.turntable_codec_args());
            a.extend(["-movflags", "+faststart"].iter().map(|s| s.to_string()));
        }
        // **A palette per file, computed from the whole turn.** A gif has 256
        // colours and ffmpeg's default is a fixed web palette, which turns a
        // smooth matcap into bands; `palettegen` reads the frames that are
        // actually in this file and `paletteuse` dithers against them. It costs
        // ffmpeg buffering the stream internally, which is its problem rather
        // than this process's.
        TurnFormat::Gif => {
            a.push("-filter_complex".into());
            a.push(
                "[0:v]split[a][b];[a]palettegen=max_colors=256[p];\
                 [b][p]paletteuse=dither=sierra2_4a"
                    .into(),
            );
            a.extend(["-loop", "0"].iter().map(|s| s.to_string()));
        }
        TurnFormat::Webp => a.extend(
            [
                "-c:v",
                "libwebp_anim",
                "-lossless",
                "0",
                "-q:v",
                "82",
                "-loop",
                "0",
            ]
            .iter()
            .map(|s| s.to_string()),
        ),
    }
    a.extend(["-f", plan.format.muxer()].iter().map(|s| s.to_string()));
    a.push(dest.to_string_lossy().into_owned());
    a
}

/// Render the turn and encode it. Blocking — the save worker calls it.
///
/// **The marks stay put, and that is the honest behaviour** (§6 M14 asks for
/// this decision by name). §6 M11 settled that a model's annotations anchor to
/// the *camera view* and not to the surface — entering edit mode freezes the
/// camera precisely because what is being marked up is a shot. A turntable
/// moves the camera, so a mark anchored to it stays exactly where it was drawn
/// while the part turns underneath: it behaves like a caption on the lens,
/// which is what it is. The cost is real and worth stating — an arrow aimed at
/// a flaw aims at it only while that flaw is facing the camera — and the
/// alternative (dropping the marks from the turn) would be the export silently
/// discarding work somebody did.
pub fn run(
    plan: &Plan,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    progress: Progress,
) -> Result<(), String> {
    let mut part = plan.dest.as_os_str().to_os_string();
    part.push(".part");
    let part = PathBuf::from(part);
    // The renderer is built here rather than borrowed from the view: this runs
    // on the save worker, and the pipeline is a hundred microseconds to make
    // against a camera the hand may be moving at the same time.
    let mut renderer = ModelRenderer::new(device);
    renderer.upload(device, &plan.scene);
    let bounds = plan.scene.bounds().unwrap_or(([0.0; 3], [10.0; 3]));
    renderer.upload_section(device, bounds, plan.section);
    renderer.set_wire(device, &plan.scene, plan.wire);
    let plane = plan.section.plane(bounds);

    let args = args(plan, &part);
    log::info!("turntable: ffmpeg {}", args.join(" "));
    let mut child = std::process::Command::new("ffmpeg")
        .args(&args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawning ffmpeg (is it on PATH?): {e}"))?;
    let mut stdin = child.stdin.take().ok_or("ffmpeg stdin")?;
    let stdout = child.stdout.take();
    let drain = std::thread::spawn(move || {
        if let Some(out) = stdout {
            for _ in BufReader::new(out).lines() {}
        }
    });
    let stderr = child.stderr.take();
    let errors = std::thread::spawn(move || {
        let mut last = String::new();
        if let Some(err) = stderr {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                last = line;
            }
        }
        last
    });

    let (w, h) = plan.size;
    let frames = plan.frames();
    let ops: Vec<&dlv_doc::edit::AnnotOp> = plan.edit.annots.iter().map(|a| &a.op).collect();
    let walk = (|| -> Result<(), String> {
        for i in 0..frames {
            // The two motions are one loop with one difference: a turntable
            // advances the camera and holds the picture of the part, a print
            // holds the camera and advances the part.
            let (orbit, reveal) = match plan.motion {
                Motion::Turntable => {
                    let mut orbit = plan.orbit;
                    orbit.azimuth =
                        plan.orbit.azimuth + std::f32::consts::TAU * i as f32 / frames as f32;
                    (orbit, plan.reveal)
                }
                Motion::Print => (plan.orbit, print_reveal(&plan.scene, plan, i)),
            };
            let rgba =
                renderer.render_to_rgba(device, queue, &orbit, plane, reveal.as_ref(), w, h)?;
            let rgba = if ops.is_empty() {
                rgba
            } else {
                // The same tiny-skia rasterizer a screenshot and a gif go
                // through, so a mark on a turntable is the same mark.
                dlv_doc::save::annotate_region(w, h, rgba, 0, 0, &ops)
                    .map_err(|e| format!("drawing the annotations: {e}"))?
            };
            stdin
                .write_all(&rgba)
                .map_err(|e| format!("piping a frame to ffmpeg: {e}"))?;
            if !progress((i + 1) as f32 / frames as f32) {
                return Err(CANCELLED.into());
            }
        }
        stdin.flush().ok();
        Ok(())
    })();
    drop(stdin);
    let status = child
        .wait()
        .map_err(|e| format!("waiting for ffmpeg: {e}"))?;
    let _ = drain.join();
    let last_error = errors.join().unwrap_or_default();
    if let Err(e) = walk {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    if !status.success() {
        let _ = std::fs::remove_file(&part);
        return Err(match last_error.is_empty() {
            true => format!("ffmpeg exited {status}"),
            false => format!("ffmpeg: {last_error}"),
        });
    }
    // Rename last: an interrupted save never replaces a good file with half of
    // one (M4's rule, kept).
    std::fs::rename(&part, &plan.dest).map_err(|e| format!("renaming into place: {e}"))
}

/// How much of the toolpath frame `i` of a print export shows.
///
/// `None` on a mesh, which cannot be here — the row is absent on one — and is
/// answered rather than asserted, because a panic on the save worker would
/// lose a file somebody asked for.
fn print_reveal(scene: &Scene, plan: &Plan, i: u32) -> Option<crate::mesh::Reveal> {
    let Scene::Path(toolpath) = scene else {
        return None;
    };
    Some(crate::mesh::Reveal::at_us(
        toolpath,
        plan.print_us(i, toolpath.total_us()),
    ))
}

/// The size a turntable is rendered at, and how much the marks have to be
/// scaled to match: the view's own pixels, capped at [`MAX_PX`] on the long
/// edge, and **even in both axes** because yuv420p has no odd dimensions.
pub fn render_size(view: (u32, u32), format: TurnFormat) -> ((u32, u32), f32) {
    let (w, h) = (view.0.max(2), view.1.max(2));
    let long = w.max(h) as f32;
    let scale = (format.max_px() as f32 / long).min(1.0);
    let even = |v: f32| ((v.round() as u32).max(2)) & !1;
    ((even(w as f32 * scale), even(h as f32 * scale)), scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(format: TurnFormat, seconds: u32) -> Plan {
        Plan {
            dest: PathBuf::from("/tmp/turn.webm"),
            scene: Arc::new(Scene::Mesh(dlv_doc::Mesh::default())),
            orbit: Orbit::default(),
            section: Section::default(),
            reveal: None,
            wire: crate::mesh::Wire::default(),
            size: (640, 480),
            seconds,
            format,
            motion: Motion::Turntable,
            edit: EditDoc::default(),
        }
    }

    /// The frame count is the duration times the format's own rate, and the
    /// two video formats and the two picture formats each have their own.
    #[test]
    fn the_frame_count_is_the_duration_at_the_formats_own_rate() {
        assert_eq!(plan(TurnFormat::Webm, 4).frames(), 120);
        assert_eq!(plan(TurnFormat::Mp4, 2).frames(), 60);
        // 20 fps, because a gif's delay is a whole number of centiseconds.
        assert_eq!(plan(TurnFormat::Gif, 4).frames(), 80);
        assert_eq!(plan(TurnFormat::Webp, 8).frames(), 160);
    }

    /// Every format pipes rawvideo in at its own rate and names its muxer
    /// explicitly, because the file it writes is a `.part`.
    #[test]
    fn each_format_pipes_rawvideo_and_names_its_muxer() {
        for (format, wants) in [
            (TurnFormat::Webm, "libvpx-vp9"),
            (TurnFormat::Mp4, "libx264"),
            (TurnFormat::Gif, "palettegen"),
            (TurnFormat::Webp, "libwebp_anim"),
        ] {
            let p = plan(format, 4);
            let joined = args(&p, Path::new("/tmp/out.part")).join(" ");
            assert!(
                joined.contains("-f rawvideo -pix_fmt rgba -s 640x480"),
                "{joined}"
            );
            assert!(
                joined.contains(&format!("-framerate {}", format.fps())),
                "{joined}"
            );
            assert!(joined.contains(wants), "{joined}");
            assert!(
                joined.contains(&format!("-f {} /tmp/out.part", format.muxer())),
                "{joined}"
            );
        }
        // Both of the looping formats say so out loud; the video containers
        // loop because a player loops them.
        for format in [TurnFormat::Gif, TurnFormat::Webp] {
            let joined = args(&plan(format, 2), Path::new("/tmp/out.part")).join(" ");
            assert!(joined.contains("-loop 0"), "{joined}");
        }
    }

    /// **The print export** (2026-08-08): the same duration ladder, spent on
    /// the clock rather than on the camera — and a short hold on the finished
    /// part so a loop does not flash past the thing that was being built.
    #[test]
    fn a_print_spends_its_duration_drawing_and_holds_the_finished_part() {
        let mut p = plan(TurnFormat::Webm, 4);
        p.motion = Motion::Print;
        // The file is exactly as long as the row asked for: the hold is inside
        // the duration, not added to it.
        assert_eq!(p.frames(), 120);
        assert_eq!(p.hold_frames(), 15, "half a second at 30 fps");
        assert_eq!(p.sweep_frames(), 105);

        // Frame 0 is the empty plate, the last frame of the sweep is the whole
        // print, and every frame of the hold is that same last one.
        let us = 600_000_000; // ten minutes of printing
        assert_eq!(p.print_us(0, us), 0);
        assert_eq!(p.print_us(104, us), us);
        for i in 105..120 {
            assert_eq!(p.print_us(i, us), us, "frame {i} of the hold");
        }
        // …and it climbs, once, all the way there.
        for i in 1..105 {
            assert!(p.print_us(i, us) > p.print_us(i - 1, us), "frame {i}");
        }
        // Half way through the sweep is half the print — the whole file
        // compressed into the window the ladder asked for.
        let half = p.print_us(52, us) as f64 / us as f64;
        assert!((half - 0.5).abs() < 0.01, "{half}");

        // A gif holds the same half second at its own rate.
        let mut g = plan(TurnFormat::Gif, 2);
        g.motion = Motion::Print;
        assert_eq!(g.frames(), 40);
        assert_eq!(g.hold_frames(), 10);
        assert_eq!(g.print_us(39, us), us);

        // **A turn has no ending to hold**: it is a loop, and frame `n` would
        // be frame 0 again.
        assert_eq!(plan(TurnFormat::Webm, 4).hold_frames(), 0);
        assert_eq!(plan(TurnFormat::Webm, 4).sweep_frames(), 120);
    }

    /// **The duration ladder** (§6 M14, extended 2026-08-08 for Brian): six
    /// rungs, opening on four seconds, and a picture format takes the slice it
    /// can honestly hold.
    #[test]
    fn the_duration_ladder_doubles_and_the_pictures_stop_early() {
        assert_eq!(DURATIONS, [1, 2, 4, 8, 15, 30]);
        assert_eq!(
            DURATIONS[DURATION_DEFAULT_ROW], 4,
            "§6 M14 names four seconds as the default and it has not moved"
        );
        // It only ever goes up, which is what makes a slider's left-to-right
        // mean "longer".
        for pair in DURATIONS.windows(2) {
            assert!(pair[1] > pair[0], "{pair:?}");
        }

        // The two video containers reach every rung; gif and webp stop at the
        // eighth second.
        for f in [TurnFormat::Webm, TurnFormat::Mp4] {
            assert_eq!(f.duration_rungs(), DURATIONS.len());
        }
        for f in [TurnFormat::Gif, TurnFormat::Webp] {
            assert_eq!(f.duration_rungs(), DURATION_PICTURE_LAST_ROW + 1);
            assert_eq!(DURATIONS[f.duration_rungs() - 1], 8);
        }

        // **And the reason is a number, so it is asserted as one.** A picture
        // format's longest turn, rendered at its own cap, has to survive being
        // opened again in this viewer — `animated.rs` truncates past its frame
        // budget, which is exactly what a full-window gif did in M14.
        // One frame at the picture cap in the window's own 3:2 shape (§1: the
        // window is 875 × 600, and a turn is rendered at the view's pixels
        // scaled down to `MAX_PX_PICTURE` on the long edge).
        let frame = (MAX_PX_PICTURE as usize) * (MAX_PX_PICTURE as usize * 2 / 3) * 4;
        for f in [TurnFormat::Gif, TurnFormat::Webp] {
            let frames = DURATIONS[f.duration_rungs() - 1] * f.fps();
            assert!(
                frames as usize * frame <= dlv_doc::animated::FRAME_BUDGET_BYTES,
                "{frames} frames of {f:?} would not reopen"
            );
            // …and the next rung up would not have.
            let over = DURATIONS[f.duration_rungs()] * f.fps();
            assert!(over as usize * frame > dlv_doc::animated::FRAME_BUDGET_BYTES);
        }
    }

    /// The reveal a print export draws on frame `i` comes out of the toolpath
    /// itself — the same `Reveal` the screen draws, from the same clock.
    #[test]
    fn a_print_frame_reveals_exactly_what_the_clock_says() {
        let toolpath = dlv_doc::gcode::parse(
            "M83\nG90\nG21\n             G1 Z0.2\nG1 X0 Y0\nG1 X20 Y0 E1 F1200\n             G1 Z0.4\nG1 X0 Y0\nG1 X20 Y0 E1 F1200\n             G1 Z0.6\nG1 X0 Y0\nG1 X20 Y0 E1 F1200\n             G1 Z0.8\nG1 X0 Y0\nG1 X20 Y0 E1 F1200\n",
        );
        let n = toolpath.extrusions.len() as u32;
        let mut p = plan(TurnFormat::Webm, 2);
        p.motion = Motion::Print;
        p.scene = Arc::new(Scene::Path(toolpath));

        let first = print_reveal(&p.scene, &p, 0).expect("a toolpath reveals");
        assert_eq!(first.complete, 0, "an empty plate");
        assert!(first.partial.is_none());
        let last = print_reveal(&p.scene, &p, p.frames() - 1).expect("reveal");
        assert_eq!(last.complete, n, "the finished part");
        // Somewhere in the middle there is a move in flight, which is the whole
        // difference between a printer and a slideshow. (Not on *every* frame:
        // one that lands exactly on a boundary has nothing half-drawn on it,
        // which is honest rather than a gap.)
        let middles: Vec<crate::mesh::Reveal> = (1..p.sweep_frames() - 1)
            .filter_map(|i| print_reveal(&p.scene, &p, i))
            .collect();
        assert!(middles.iter().all(|r| r.complete <= n));
        assert!(middles.iter().any(|r| r.complete > 0 && r.complete < n));
        assert!(middles.iter().any(|r| r.partial.is_some()));
        // A mesh cannot get here — the row is absent on one — and says so
        // rather than panicking on the save worker.
        assert!(print_reveal(&Scene::Mesh(Default::default()), &p, 3).is_none());
    }

    /// A window bigger than the cap comes down together — and the scale it came
    /// down by is what the marks are scaled by, so the picture is the same
    /// picture.
    #[test]
    fn the_render_size_is_capped_and_always_even() {
        let ((w, h), scale) = render_size((1750, 1200), TurnFormat::Webm);
        assert_eq!((w, h), (1280, 878));
        assert!((scale - 1280.0 / 1750.0).abs() < 1e-4);
        // Under the cap nothing moves but the odd pixel.
        let ((w, h), scale) = render_size((875, 601), TurnFormat::Mp4);
        assert_eq!((w, h), (874, 600));
        assert_eq!(scale, 1.0);
        // A gif stops earlier, because it keeps every frame whole.
        let ((w, h), scale) = render_size((948, 1066), TurnFormat::Gif);
        assert_eq!((w, h), (640, 720));
        assert!((scale - 720.0 / 1066.0).abs() < 1e-4);
    }
}
