//! **Scrubbing and playing a print** (the hands-on review's third item) — the
//! transport a G-code file gets, built out of the video player's own grammar.
//!
//! A toolpath is the one file this application opens that has a *time* in it
//! and no pictures: a printer will spend twenty minutes drawing it, in an order
//! the file states exactly, and until now the viewer showed all twenty minutes
//! at once. So `.gcode` grows the same strip a clip has — a scrubbable position
//! bar, `k`/`Space` to play, `j`/`l` to shuttle, `[`/`]` for the ends, `,`/`.`
//! to step — and playing it draws the path on in command order, which is
//! watching what the printer will do.
//!
//! **The clock is the print's own time**, feed-derived, and it lives in
//! `dlv_doc::gcode` beside the moves it is made of (`Toolpath::total_us` says
//! why, and what it deliberately leaves out). Everything here is the *transport*
//! over it and nothing else: no toolpath is parsed in this file and no pixel is
//! drawn by it.
//!
//! **Three decisions, recorded.**
//!
//! 1. **Play is compressed and the numbers are not.** A twenty-minute print
//!    played at real time is not a preview, it is a kettle. So `k` runs the
//!    clock at [`PrintTransport::base_rate`] — a power of two fitted so the
//!    whole file takes about [`TARGET_PLAY_S`] seconds — while the strip's
//!    labels stay in *printed minutes*. The shuttle ladder then multiplies that
//!    base, so `2×` on the strip means "twice as fast as this print plays",
//!    exactly as `2×` on a clip means twice as fast as that clip plays. The
//!    compression is stated out loud the first time it is used, because it is a
//!    fact about the session rather than about the file.
//! 2. **Two step sizes, and they are the file's own units.** `,`/`.` move by one
//!    **command**, which is the finest thing a G-code file has (a clip's frame),
//!    and `PgUp`/`PgDn` move by one **layer**, which is the unit a print is
//!    discussed in — and is the PDF's page grammar on the one other file that
//!    has a stack of numbered things in it. `J`/`L` keep their role as the
//!    coarse skip and move **ten layers**, which is a clip's ±10 s: far enough
//!    to be somewhere else, near enough to still be reading the same print.
//! 3. **`[` and `]` are the ends of the print**, as they are the ends of a clip.
//!    A print has no in and out points to walk, so there is nothing else for
//!    them to mean here.

use std::sync::Arc;
use std::time::{Duration, Instant};

use dlv_doc::gcode::Toolpath;
use dlv_doc::model::Scene;

use crate::playback::{TransportState, SHUTTLE_MAX, STRIP_LINGER};

/// How long the whole print should take to play, at the fitted base rate.
///
/// Twenty seconds is the length of a thing you watch rather than a thing you
/// leave running: long enough that a 24-layer box is legibly built up a layer at
/// a time, short enough that you would sit through it twice.
const TARGET_PLAY_S: f64 = 20.0;

/// The coarse skip, in layers — what `J`/`L` move by (see the module note).
pub const SKIP_LAYERS: i64 = 10;

/// The transport over one open toolpath.
pub struct PrintTransport {
    /// The scene the clock belongs to. Held as the `Arc` the model view already
    /// has, so nothing here is a second copy of a file that can run to a
    /// million segments.
    scene: Arc<Scene>,
    position_us: i64,
    duration_us: i64,
    playing: bool,
    /// The shuttle multiple, **relative to [`Self::base_rate`]** — 1.0 while a
    /// print is simply playing, which is what puts the total back on the strip.
    rate: f64,
    /// What one times means for this file: the compression that fits it into
    /// [`TARGET_PLAY_S`].
    base_rate: f64,
    /// Has the compression been said out loud yet this session?
    announced: bool,
    /// When the clock was last advanced. Playback is wall-clock rather than
    /// frame-counted, so a dropped frame loses no print time.
    ticked_at: Instant,
    last_bump: Instant,
    activity_at: Instant,
    /// Where the layer boundaries fall on the track, computed **once**.
    ///
    /// The lane draws them every frame and they cannot move — the file is not
    /// going to grow a layer while it is open — so a `Vec` rebuilt per frame
    /// was a per-frame allocation for an answer that never changes. Half of
    /// 2026-08-08's orbit fix; the other half is `Toolpath::layer_first`.
    layers: Vec<f32>,
}

impl PrintTransport {
    /// Open a transport over `scene`, or `None` if it is a mesh (which has no
    /// order to play) or a toolpath with no clock in it.
    pub fn new(scene: Arc<Scene>, now: Instant) -> Option<PrintTransport> {
        let duration_us = match scene.as_ref() {
            Scene::Path(toolpath) => toolpath.total_us(),
            Scene::Mesh(_) => return None,
        };
        if duration_us <= 0 {
            return None;
        }
        let layers = match scene.as_ref() {
            Scene::Path(toolpath) => toolpath.layer_fractions(),
            Scene::Mesh(_) => Vec::new(),
        };
        Some(PrintTransport {
            scene,
            position_us: 0,
            duration_us,
            playing: false,
            rate: 1.0,
            base_rate: fit_rate(duration_us),
            announced: false,
            ticked_at: now,
            last_bump: now,
            activity_at: now,
            layers,
        })
    }

    fn toolpath(&self) -> &Toolpath {
        match self.scene.as_ref() {
            Scene::Path(t) => t,
            // Unreachable by construction — `new` refuses a mesh — and answered
            // rather than asserted, because a panic in a draw loop is worse than
            // a still picture.
            Scene::Mesh(_) => unreachable!("a print transport is only made over a toolpath"),
        }
    }

    /// **Is the print being scrubbed at all?** At rest at the very start with
    /// nothing playing, the file shows fully drawn, exactly as it did before
    /// this existed — a `.gcode` you merely opened is a picture of the whole
    /// print, and the transport is something you reach for.
    pub fn revealing(&self) -> bool {
        self.playing || self.position_us > 0
    }

    /// Where the reveal has got to: complete extrusions, and how far through the
    /// one in flight.
    pub fn at(&self) -> (usize, f32) {
        if !self.revealing() {
            let n = self.toolpath().extrusions.len();
            return (n, 0.0);
        }
        self.toolpath().at_us(self.position_us)
    }

    pub fn position_us(&self) -> i64 {
        self.position_us
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    /// The strip's own view of it. `rate` is the shuttle multiple rather than
    /// the compression, so the strip says `2×` for the same reason a clip's
    /// does — see decision 1 in the module note.
    pub fn state(&self) -> TransportState {
        TransportState {
            position_us: self.position_us,
            duration_us: self.duration_us,
            playing: self.playing,
            rate: self.rate,
            // A print makes no sound, and the strip's volume slot is silent for
            // it rather than saying "muted", which would be a claim about audio
            // that does not exist.
            muted: false,
            volume: 1.0,
            looping: false,
            live: false,
        }
    }

    /// Advance the clock. Returns true when the picture changed, which is what
    /// asks for the next frame.
    ///
    /// `looping` is `L`'s switch, handed in rather than stored: it belongs to
    /// the session and this transport belongs to one open file, and a print
    /// that remembered its own answer would go on looping after the key that
    /// asked for it had been pressed again.
    pub fn tick(&mut self, now: Instant, looping: bool) -> bool {
        let elapsed = now.saturating_duration_since(self.ticked_at);
        self.ticked_at = now;
        if !self.playing {
            return false;
        }
        let advance = (elapsed.as_micros() as f64 * self.base_rate * self.rate) as i64;
        let before = self.position_us;
        self.position_us = (self.position_us + advance).clamp(0, self.duration_us);
        // Running off either end stops, rather than looping: a print finishes.
        // (A clip does the same, and for the same reason it is not a gif.)
        //
        // Unless `L` is on, in which case it wraps to the other end and keeps
        // its rate: the print is being *watched*, and the last layer going
        // down is exactly the moment you want to see the first one again. The
        // wrap is the clock's alone — there is no decoder and no audio here,
        // so a print's loop has no join to hide.
        if self.position_us == self.duration_us && advance > 0
            || self.position_us == 0 && advance < 0
        {
            if looping {
                self.position_us = if advance > 0 { 0 } else { self.duration_us };
            } else {
                self.playing = false;
                self.rate = 1.0;
            }
        }
        self.activity_at = now;
        before != self.position_us
    }

    /// `k` / `Space`. Returns the sentence to toast, the first time the
    /// compression is used — see decision 1.
    pub fn play_pause(&mut self, now: Instant) -> Option<String> {
        self.note_activity(now);
        self.ticked_at = now;
        self.playing = !self.playing;
        // **Pausing steps off the ladder in both directions.** The rung is put
        // back so the strip stops saying `8×` over a print that is standing
        // still, and `shuttle` reads `playing` rather than this number anyway —
        // two halves of one convention, and the one Brian's hands asked for on
        // 2026-08-08.
        self.rate = 1.0;
        if !self.playing {
            return None;
        }
        // Pressing play at the end starts again, which is what a play button
        // means on something that has finished.
        if self.position_us >= self.duration_us {
            self.position_us = 0;
        }
        if self.announced {
            return None;
        }
        self.announced = true;
        Some(format!(
            "Printing at {}× — {} in {}",
            self.base_rate as i64,
            crate::ui::transport::timecode(self.duration_us),
            crate::ui::transport::timecode((self.duration_us as f64 / self.base_rate) as i64)
        ))
    }

    /// `j` / `l`, on the ladder every transport in this project shares.
    ///
    /// **A print that is not playing is off the ladder** — see
    /// [`crate::playback::ladder_rung`]. Pausing at 8× and pressing `l` plays
    /// at 1× again, and so do `j` after a pause (at -1×), a print stopped at
    /// its own end, and one parked by a step or an edge key: everything that
    /// stops a print starts the next shuttle from the bottom.
    pub fn shuttle(&mut self, dir: f64, held: bool, now: Instant) {
        self.note_activity(now);
        let current = crate::playback::ladder_rung(self.playing, self.rate, false);
        if let Some(rate) =
            crate::playback::shuttle_step(current, dir, held, &mut self.last_bump, now)
        {
            self.rate = rate * dir;
            self.playing = true;
            self.ticked_at = now;
        }
    }

    /// `,` / `.` — one **command**, which is one extruding move.
    ///
    /// The half-step rule every frame-stepper has: forward lands on the start of
    /// the next move, and back lands on the start of *this* one unless the
    /// playhead is already sitting on it, in which case it lands on the one
    /// before. So stepping back and forward returns you where you were.
    pub fn step(&mut self, forward: bool, now: Instant) {
        self.note_activity(now);
        self.playing = false;
        let toolpath = self.toolpath();
        let count = toolpath.extrusions.len();
        let (i, fraction) = toolpath.at_us(self.position_us);
        let target = if forward {
            i + 1
        } else if fraction > 0.0 {
            i
        } else {
            i.saturating_sub(1)
        };
        self.position_us = if target >= count {
            self.duration_us
        } else {
            toolpath.start_us(target)
        };
    }

    /// `PgUp` / `PgDn`, and `J` / `L` at ten of them — one layer of the print.
    ///
    /// It lands on the **start** of a layer, which is the only position on it a
    /// person means: "show me layer 12" is a request to see it printed, not to
    /// arrive halfway through its infill.
    pub fn step_layer(&mut self, delta: i64, now: Instant) -> usize {
        self.note_activity(now);
        self.playing = false;
        let toolpath = self.toolpath();
        let count = toolpath.layer_count() as i64;
        let here = toolpath.layer_at_us(self.position_us) as i64;
        // Going back from *inside* a layer means the start of this one, the way
        // a track-back button on a music player does.
        let inside = toolpath
            .layer_start_us(here as usize)
            .is_some_and(|s| self.position_us > s);
        let target = if delta < 0 && inside && delta == -1 {
            here
        } else {
            (here + delta).clamp(0, count.saturating_sub(1))
        };
        let target = target.clamp(0, count.saturating_sub(1));
        self.position_us = toolpath
            .layer_start_us(target as usize)
            .unwrap_or(self.position_us);
        target.max(0) as usize
    }

    /// `[` / `]`: the two ends of the print.
    pub fn seek_edge(&mut self, end: bool, now: Instant) {
        self.note_activity(now);
        self.playing = false;
        self.position_us = if end { self.duration_us } else { 0 };
    }

    /// A scrub on the position bar.
    pub fn seek_fraction(&mut self, f: f32, now: Instant) {
        self.note_activity(now);
        self.position_us = (f.clamp(0.0, 1.0) as f64 * self.duration_us as f64) as i64;
    }

    /// Which layer the head is on, for the strip's caption.
    pub fn layer(&self) -> usize {
        self.toolpath().layer_at_us(self.position_us)
    }

    pub fn layer_count(&self) -> usize {
        self.toolpath().layer_count()
    }

    /// Where the layer boundaries fall on the track, 0..1 — what the timeline
    /// lane draws.
    pub fn layer_fractions(&self) -> &[f32] {
        &self.layers
    }

    pub fn note_activity(&mut self, now: Instant) {
        self.activity_at = now;
    }

    /// The strip's auto-hide, on the clip's own clock — except while the print
    /// is playing, where the strip is the instrument and must not go away.
    pub fn strip_alpha(&self, now: Instant) -> f32 {
        if self.playing {
            return 1.0;
        }
        let since = now.saturating_duration_since(self.activity_at);
        if since < STRIP_LINGER {
            return 1.0;
        }
        let fade = since - STRIP_LINGER;
        (1.0 - fade.as_secs_f32() / STRIP_FADE.as_secs_f32()).clamp(0.0, 1.0)
    }

    /// When the strip next needs redrawing, so an idle event loop can sleep
    /// until then.
    pub fn strip_deadline(&self) -> Instant {
        self.activity_at + STRIP_LINGER + STRIP_FADE
    }
}

/// How long the strip takes to fade once its linger is up.
const STRIP_FADE: Duration = Duration::from_millis(400);

/// **The compression `k` plays at**: a power of two, fitted so the print takes
/// about [`TARGET_PLAY_S`].
///
/// A power of two rather than the exact ratio, because the shuttle ladder is
/// powers of two and a base of 7.15 would make every rung on the strip a number
/// nobody could hold — and because the *point* of the number is that it is
/// roughly right, not that a 143-second print plays in exactly twenty seconds.
/// Clamped into the ladder at both ends: a print short enough to watch in real
/// time is watched in real time, and one long enough to need more than
/// [`SHUTTLE_MAX`] gets [`SHUTTLE_MAX`] and takes as long as it takes.
pub fn fit_rate(duration_us: i64) -> f64 {
    let seconds = duration_us as f64 / 1_000_000.0;
    if seconds <= TARGET_PLAY_S {
        return 1.0;
    }
    let want = seconds / TARGET_PLAY_S;
    let rung = 2f64.powf(want.log2().round());
    rung.clamp(1.0, SHUTTLE_MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn print(minutes: f64) -> Arc<Scene> {
        // A toolpath of `n` 20 mm walls at 20 mm/s — one second each, so the
        // arithmetic in these tests is all readable.
        let seconds = (minutes * 60.0) as i64;
        let mut text = String::from("M83\nG90\nG21\n");
        for layer in 0..seconds.max(1) {
            text.push_str(&format!("G1 Z{:.2}\nG1 X0 Y0\n", 0.2 * (layer + 1) as f64));
            text.push_str("G1 X20 Y0 E1 F1200\n");
        }
        Arc::new(Scene::Path(dlv_doc::gcode::parse(&text)))
    }

    #[test]
    fn a_print_that_is_watchable_plays_at_one_times_and_a_long_one_is_compressed() {
        // Under twenty seconds is watched in real time.
        assert_eq!(fit_rate(10_000_000), 1.0);
        assert_eq!(fit_rate(20_000_000), 1.0);
        // …and past it, the nearest power of two.
        assert_eq!(fit_rate(143_000_000), 8.0); // the M14 fixture: 2m 23s
        assert_eq!(fit_rate(1_200_000_000), 64.0); // 20 minutes
                                                   // A four-hour print gets the ladder's ceiling and no more.
        assert_eq!(fit_rate(14_400_000_000), SHUTTLE_MAX);
        assert_eq!(fit_rate(0), 1.0);
        // Every answer is a rung of the shuttle ladder, which is what makes
        // `2×` on the strip mean something next to it.
        for us in [1, 30_000_000, 500_000_000, 9_000_000_000] {
            let r = fit_rate(us);
            assert!(
                (1.0..=SHUTTLE_MAX).contains(&r) && r.log2().fract() == 0.0,
                "{r}"
            );
        }
    }

    #[test]
    fn a_mesh_has_no_transport_and_a_toolpath_does() {
        let now = Instant::now();
        let mesh = Arc::new(Scene::Mesh(Default::default()));
        assert!(PrintTransport::new(mesh, now).is_none());
        let t = PrintTransport::new(print(1.0), now).expect("a print has a clock");
        assert_eq!(t.duration_us, 60_000_000);
        assert_eq!(t.layer_count(), 60);
    }

    /// **At rest, the whole print is drawn** — a `.gcode` you merely opened
    /// looks exactly as it did before the transport existed.
    #[test]
    fn nothing_is_hidden_until_the_transport_is_touched() {
        let now = Instant::now();
        let mut t = PrintTransport::new(print(1.0), now).expect("clock");
        assert!(!t.revealing());
        assert_eq!(t.at().0, 60, "all sixty moves");
        t.seek_fraction(0.5, now);
        assert!(t.revealing());
        assert_eq!(t.at().0, 30);
        // …and coming all the way back to the start is a scrub to zero, which
        // is a print about to begin rather than a print already finished.
        t.seek_edge(false, now);
        assert!(!t.revealing());
    }

    /// The clock advances by wall time times the compression, and stops at the
    /// end rather than looping.
    #[test]
    fn playing_advances_the_print_clock_and_stops_at_the_end() {
        let t0 = Instant::now();
        let mut t = PrintTransport::new(print(1.0), t0).expect("clock");
        assert_eq!(t.base_rate, 4.0, "60 s of print in about 20");
        let toast = t.play_pause(t0).expect("the compression is said once");
        assert!(toast.contains("4×"), "{toast}");
        assert!(t.play_pause(t0).is_none(), "and only once");
        t.play_pause(t0);

        // One second of wall clock is four seconds of print.
        assert!(t.tick(t0 + Duration::from_secs(1), false));
        assert_eq!(t.position_us, 4_000_000);
        // `l` doubles it, on the ladder — and the strip says 2× because that is
        // twice as fast as this print plays.
        t.shuttle(1.0, false, t0);
        assert_eq!(t.state().rate, 2.0);
        // (the shuttle restarts the clock, so this is one more wall second)
        t.tick(t0 + Duration::from_secs(1), false);
        assert_eq!(t.position_us, 12_000_000);

        // Running off the end stops.
        t.tick(t0 + Duration::from_secs(60), false);
        assert_eq!(t.position_us, 60_000_000);
        assert!(!t.is_playing());
        assert_eq!(t.state().rate, 1.0);
        // …and play from a finished print starts it again.
        t.play_pause(t0);
        assert_eq!(t.position_us, 0);
    }

    /// **With `L` on, the end is the beginning.** The same run that stops
    /// above wraps instead, keeps its rate, and goes on playing — which is the
    /// whole of a print's loop, since there is nothing here but a clock.
    #[test]
    fn a_looping_print_wraps_at_the_last_layer_and_keeps_going() {
        let t0 = Instant::now();
        let mut t = PrintTransport::new(print(1.0), t0).expect("clock");
        t.play_pause(t0);
        t.tick(t0 + Duration::from_secs(60), true);
        assert_eq!(t.position_us, 0, "it wrapped rather than stopping");
        assert!(t.is_playing());
        assert_eq!(t.state().rate, 1.0);
        // …and running backwards off the front wraps the other way, because a
        // loop reversed is still a loop.
        t.shuttle(-1.0, false, t0);
        t.tick(t0 + Duration::from_secs(60), true);
        assert_eq!(t.position_us, t.duration_us);
        assert!(t.is_playing());
    }

    /// **A pause puts the shuttle ladder back on the bottom rung** — Brian's
    /// 2026-08-08 report: `l` to 8×, `k`, and the next `l` played at 16×.
    #[test]
    fn pausing_steps_off_the_shuttle_ladder_in_both_directions() {
        let t0 = Instant::now();
        let mut t = PrintTransport::new(print(1.0), t0).expect("clock");
        // Four presses up the ladder, exactly as a hand makes them.
        for want in [1.0, 2.0, 4.0, 8.0] {
            t.shuttle(1.0, false, t0);
            assert_eq!(t.state().rate, want);
        }
        assert!(t.is_playing());
        // `k` pauses…
        t.play_pause(t0);
        assert!(!t.is_playing());
        assert_eq!(t.state().rate, 1.0, "and the strip stops saying 8×");
        // …and the next `l` plays at the base rate rather than at 16×.
        t.shuttle(1.0, false, t0);
        assert_eq!(t.state().rate, 1.0, "the ladder restarts after a pause");
        assert!(t.is_playing());

        // `j` is the same sentence backwards: back up the ladder, pause, and
        // the next `j` runs in reverse at one times.
        t.shuttle(-1.0, false, t0);
        t.shuttle(-1.0, false, t0);
        assert_eq!(t.state().rate, -2.0);
        t.play_pause(t0);
        t.shuttle(-1.0, false, t0);
        assert_eq!(t.state().rate, -1.0, "and so does the reverse ladder");

        // Everything else that stops a print does it too: running off the end,
        // a frame step, an edge key. They all leave `playing` false, which is
        // the one thing the rung is read through.
        t.shuttle(1.0, false, t0);
        t.shuttle(1.0, false, t0);
        assert_eq!(t.state().rate, 2.0);
        t.step(true, t0);
        t.shuttle(1.0, false, t0);
        assert_eq!(t.state().rate, 1.0, "a step is a pause with a destination");
        t.shuttle(1.0, false, t0);
        t.seek_edge(true, t0);
        t.shuttle(1.0, false, t0);
        assert_eq!(t.state().rate, 1.0, "and so is landing on an end");
        // …but a ladder nobody interrupted still doubles, which is the half of
        // this that must not change.
        t.shuttle(1.0, false, t0);
        t.shuttle(1.0, false, t0);
        assert_eq!(t.state().rate, 4.0);
    }

    /// `,`/`.` step one command, and stepping back and forward returns you
    /// exactly where you were.
    #[test]
    fn a_step_is_one_command_and_is_reversible() {
        let now = Instant::now();
        let mut t = PrintTransport::new(print(0.2), now).expect("clock"); // 12 moves
        t.seek_fraction(0.5, now);
        let at = t.position_us;
        t.step(true, now);
        assert!(t.position_us > at);
        t.step(false, now);
        assert_eq!(t.at().0, 6, "back on the boundary it started from");
        t.step(false, now);
        assert_eq!(t.at().0, 5);
        // Neither end runs away.
        t.seek_edge(false, now);
        t.step(false, now);
        assert_eq!(t.position_us, 0);
        t.seek_edge(true, now);
        t.step(true, now);
        assert_eq!(t.position_us, t.duration_us);
    }

    /// `PgUp`/`PgDn` walk layers and land on the start of one; `J`/`L` do the
    /// same ten at a time.
    #[test]
    fn a_layer_step_lands_on_the_start_of_a_layer() {
        let now = Instant::now();
        let mut t = PrintTransport::new(print(0.5), now).expect("clock"); // 30 layers
        assert_eq!(t.step_layer(1, now), 1);
        assert_eq!(t.layer(), 1);
        assert_eq!(t.step_layer(SKIP_LAYERS, now), 11);
        assert_eq!(t.step_layer(-1, now), 10);
        // From the middle of a layer, one back is the start of *this* one.
        t.seek_fraction(0.355, now);
        let inside = t.layer();
        assert_eq!(t.step_layer(-1, now), inside);
        assert_eq!(t.step_layer(-1, now), inside - 1);
        // Both ends clamp.
        assert_eq!(t.step_layer(-999, now), 0);
        assert_eq!(t.step_layer(999, now), 29);
        // Every landing is on a boundary the timeline lane also draws — and the
        // lane's ticks are **measured once** and handed out as a slice, since
        // it asks for them on every frame and they cannot move (2026-08-08's
        // orbit fix).
        let ticks = t.layer_fractions().to_vec();
        assert_eq!(ticks.len(), 30);
        let Scene::Path(toolpath) = t.scene.as_ref() else {
            unreachable!("a print transport is over a toolpath")
        };
        assert_eq!(ticks, toolpath.layer_fractions(), "the toolpath's own");
        t.seek_fraction(0.5, now);
        t.play_pause(now);
        assert_eq!(
            t.layer_fractions(),
            ticks,
            "and scrubbing does not move them"
        );
        t.step_layer(-999, now);
        for want in 0..30 {
            assert_eq!(t.layer(), want);
            t.step_layer(1, now);
        }
    }

    /// The strip is up while a print plays and fades when it is left alone —
    /// the clip's own rule, which is what makes the two feel like one control.
    #[test]
    fn the_strip_stays_up_while_it_plays_and_fades_when_it_does_not() {
        let t0 = Instant::now();
        let mut t = PrintTransport::new(print(1.0), t0).expect("clock");
        assert_eq!(t.strip_alpha(t0), 1.0);
        assert_eq!(t.strip_alpha(t0 + STRIP_LINGER + STRIP_FADE * 2), 0.0);
        t.play_pause(t0);
        assert_eq!(t.strip_alpha(t0 + STRIP_LINGER + STRIP_FADE * 2), 1.0);
        assert!(t.strip_deadline() > t0);
    }
}
