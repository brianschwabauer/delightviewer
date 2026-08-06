//! Transport for temporal media (§4.6, §5, §6 M2) — one `dv-playback`
//! controller, driven by the reserved transport keys.
//!
//! The controller is created **lazily**, the first time a video or audio file
//! is opened (§4.1: "defer cpal init until something actually plays"). A
//! session that only ever looks at photographs never opens an audio device and
//! never starts a decode thread. Once created it is kept: it costs ~25 ms to
//! build and switching files is one `set_source`.
//!
//! The shuttle ladder is delightvideo's, ported verbatim from
//! `dv-app/src/state.rs` (§7.3 there): discrete presses double 1× → 128×
//! instantly, a *held* key is paced to one doubling per 0.55 s, and a
//! direction change (or a press from stopped) restarts at 1×. Audio is audible
//! at forward rates up to 2× and muted above — that rule lives in dv-playback
//! and the viewer inherits it.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use dlv_doc::DocKind;
use dv_playback::{Playback, SourceSpec};

use crate::state::TemporalInfo;
use crate::video::{FrameConverter, FrameTex};

/// Ladder ceiling (§7.3).
pub const SHUTTLE_MAX: f64 = 128.0;
/// Minimum time between ladder steps while the key is HELD, so a key-repeat
/// sweeps the ladder instead of exploding to 128× (§7.3).
pub const SHUTTLE_HOLD_STEP: Duration = Duration::from_millis(550);
/// `J`/`L` skip.
pub const SKIP_US: i64 = 10_000_000;
/// One `Shift+↑`/`↓` step.
pub const VOLUME_STEP: f32 = 0.1;
/// How long the transport strip stays up after the last pointer or transport
/// activity.
pub const STRIP_LINGER: Duration = Duration::from_millis(2500);

/// Next shuttle rate for a `j`/`l` press — `None` means "keep the current
/// rate", which is how a held key is paced. Ported from delightvideo's
/// `shuttle_step` (§7.3); `held` is "this press came from key repeat".
pub fn shuttle_step(
    current: f64,
    dir: f64,
    held: bool,
    last_bump: &mut Instant,
    now: Instant,
) -> Option<f64> {
    if current * dir > 0.0 {
        if held && now.duration_since(*last_bump) < SHUTTLE_HOLD_STEP {
            return None;
        }
        *last_bump = now;
        Some((current.abs() * 2.0).min(SHUTTLE_MAX))
    } else {
        *last_bump = now;
        Some(1.0)
    }
}

/// What the transport strip needs to draw itself.
#[derive(Clone, Copy)]
pub struct TransportState {
    pub position_us: i64,
    pub duration_us: i64,
    pub playing: bool,
    pub rate: f64,
    pub muted: bool,
    pub volume: f32,
}

/// The file the controller currently has open.
struct Active {
    path: PathBuf,
    kind: DocKind,
    has_video: bool,
}

/// The viewer's whole temporal-media side: a controller, the NV12→RGBA
/// converter feeding the view transform, and the bits of UI state the
/// transport owns.
pub struct Player {
    pb: Playback,
    converter: FrameConverter,
    active: Option<Active>,
    volume: f32,
    muted: bool,
    last_bump: Instant,
    /// Last pointer/transport activity — the strip's auto-hide clock.
    activity_at: Instant,
    /// The frame currently converted and on screen (pts, source serial).
    shown: Option<(i64, u64)>,
    /// A decode is expected to land shortly (a new source, a seek, a step).
    /// The controller publishes frames on its own thread with no callback, so
    /// this is what tells the event loop to stay awake for the next few
    /// milliseconds instead of sleeping through the frame it just asked for.
    awaiting: bool,
}

impl Player {
    /// Build the controller. Called on the first temporal file, never before.
    pub fn new(
        device: &egui_wgpu::wgpu::Device,
        queue: &egui_wgpu::wgpu::Queue,
        now: Instant,
    ) -> Player {
        let t = Instant::now();
        let pb = Playback::new(device.clone(), queue.clone());
        log::info!(
            "t+{:>6.1}ms  playback-started  (cpal + controller in {:?})",
            crate::since_start_ms(),
            t.elapsed()
        );
        Player {
            converter: FrameConverter::new(device),
            pb,
            active: None,
            volume: 1.0,
            muted: false,
            last_bump: now,
            activity_at: now,
            shown: None,
            awaiting: false,
        }
    }

    pub fn kind(&self) -> Option<DocKind> {
        self.active.as_ref().map(|a| a.kind)
    }

    pub fn has_video(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.has_video)
    }

    /// Open `path` — paused, at the first frame. A viewer opens a file the way
    /// a quick look does: showing it, not playing it.
    pub fn open(&mut self, path: &Path, info: &TemporalInfo, now: Instant) {
        if self.active.as_ref().is_some_and(|a| a.path == path) {
            return;
        }
        self.pb.set_source(
            SourceSpec {
                path: path.to_path_buf(),
                keyframe_index: None,
                proxy: None,
                proxy_index: None,
                has_video: info.has_video,
                has_audio: info.has_audio,
                snap_fps: None,
            },
            0,
            false,
        );
        // No `set_rate(1.0)` here, however tempting: dv-playback's `SetRate`
        // *starts playback* as a side effect, and `SetSource` already resets
        // the rate to 1×. Calling it would auto-play every file that was
        // opened to be looked at.
        self.active = Some(Active {
            path: path.to_path_buf(),
            kind: info.kind,
            has_video: info.has_video,
        });
        self.activity_at = now;
        self.shown = None;
        self.awaiting = info.has_video;
        log::info!(
            "t+{:>6.1}ms  playback-source  {} ({:?}, {} µs)",
            crate::since_start_ms(),
            path.display(),
            info.kind,
            info.duration_us
        );
    }

    /// Stop playing and forget the source — navigating to a still must not
    /// leave audio running behind the picture.
    pub fn close(&mut self, renderer: &mut egui_wgpu::Renderer) {
        self.shown = None;
        self.awaiting = false;
        if self.active.take().is_some() {
            self.pb.pause();
            self.pb.clear_source();
        }
        self.converter.clear(renderer);
    }

    pub fn state(&self) -> TransportState {
        TransportState {
            position_us: self.pb.position_us(),
            duration_us: self.pb.duration_us(),
            playing: self.pb.is_playing(),
            rate: self.pb.rate(),
            muted: self.muted,
            volume: self.volume,
        }
    }

    pub fn is_playing(&self) -> bool {
        self.active.is_some() && self.pb.is_playing()
    }

    /// True while a requested frame has not arrived yet.
    pub fn awaiting_frame(&self) -> bool {
        self.awaiting
    }

    /// The decoded frame, converted to something the view transform can draw.
    pub fn frame(
        &mut self,
        device: &egui_wgpu::wgpu::Device,
        queue: &egui_wgpu::wgpu::Queue,
        renderer: &mut egui_wgpu::Renderer,
        grade: &dlv_doc::grade::GradeParams,
    ) -> Option<FrameTex> {
        if !self.has_video() {
            return None;
        }
        let frame = self.pb.current_frame()?;
        let key = (frame.pts_us, frame.source_serial);
        if self.shown != Some(key) {
            self.shown = Some(key);
            self.awaiting = false;
        }
        Some(self.converter.convert(device, queue, renderer, &frame, grade))
    }


    // ── Transport commands ─────────────────────────────────────────────────

    pub fn note_activity(&mut self, now: Instant) {
        self.activity_at = now;
    }

    /// Strip opacity at `now`: solid while active, then a short fade out. A
    /// paused player keeps its controls — only playback earns the fade
    /// (delightstack Video's inactivity timer runs only while playing).
    pub fn strip_alpha(&self, now: Instant) -> f32 {
        if !self.pb.is_playing() {
            return 1.0;
        }
        let age = now.saturating_duration_since(self.activity_at);
        if age < STRIP_LINGER {
            1.0
        } else {
            let fade = (age - STRIP_LINGER).as_secs_f32() / 0.25;
            (1.0 - fade).clamp(0.0, 1.0)
        }
    }

    /// The next moment the strip changes appearance, so the repaint policy can
    /// stop asking for frames once it is gone.
    pub fn strip_deadline(&self) -> Instant {
        self.activity_at + STRIP_LINGER + Duration::from_millis(250)
    }

    pub fn play_pause(&mut self, now: Instant) {
        self.note_activity(now);
        if self.pb.is_playing() {
            self.pb.pause();
            // The clock is the audio clock while audio is audible (§4.4), so
            // this line is also the evidence that the cpal stream is running.
            log::info!(
                "t+{:>6.1}ms  playback-paused  at {} µs",
                crate::since_start_ms(),
                self.pb.position_us()
            );
        } else {
            // Play always resumes at 1×: a `k` after shuttling at 32× means
            // "watch this", not "keep flying".
            if self.pb.rate() != 1.0 {
                self.pb.set_rate(1.0);
            }
            if self.pb.position_us() + 20_000 >= self.pb.duration_us() {
                self.pb.seek(0);
            }
            self.pb.play();
        }
    }

    pub fn shuttle(&mut self, dir: f64, held: bool, now: Instant) {
        self.note_activity(now);
        let current = if self.pb.is_playing() {
            self.pb.rate()
        } else {
            0.0
        };
        if let Some(next) = shuttle_step(current, dir, held, &mut self.last_bump, now) {
            self.pb.set_rate(dir * next);
        }
        self.pb.play();
    }

    pub fn skip(&mut self, delta_us: i64, now: Instant) {
        self.note_activity(now);
        self.seek_to(self.pb.position_us() + delta_us);
    }

    /// `[` / `]` — a single file's "edges" are its start and its end.
    pub fn seek_edge(&mut self, end: bool, now: Instant) {
        self.note_activity(now);
        let to = if end {
            (self.pb.duration_us() - 40_000).max(0)
        } else {
            0
        };
        self.seek_to(to);
    }

    pub fn step(&mut self, frames: i64, now: Instant) {
        self.note_activity(now);
        if self.pb.is_playing() {
            self.pb.pause();
        }
        self.awaiting = self.has_video();
        self.pb.step(frames);
    }

    pub fn seek_to(&mut self, us: i64) {
        let dur = self.pb.duration_us().max(0);
        self.awaiting = self.has_video();
        self.pb.seek(us.clamp(0, dur));
    }

    /// Seek to a fraction of the duration — the waveform's click/drag (§4.6).
    pub fn seek_fraction(&mut self, f: f32, now: Instant) {
        self.note_activity(now);
        let dur = self.pb.duration_us().max(0);
        self.seek_to((f.clamp(0.0, 1.0) as f64 * dur as f64) as i64);
    }

    pub fn toggle_mute(&mut self, now: Instant) -> bool {
        self.note_activity(now);
        self.muted = !self.muted;
        self.pb.set_muted(self.muted);
        self.muted
    }

    pub fn nudge_volume(&mut self, delta: f32, now: Instant) -> f32 {
        self.note_activity(now);
        self.volume = (self.volume + delta).clamp(0.0, 1.0);
        self.pb.set_volume(self.volume);
        // Nudging the volume up is also how you unmute — a level nobody can
        // hear because of a mute they forgot about is a bug report.
        if self.muted && delta > 0.0 {
            self.muted = false;
            self.pb.set_muted(false);
        }
        self.volume
    }

    pub fn shutdown(&mut self) {
        self.pb.pause();
        self.pb.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discrete_presses_double_up_the_ladder_to_128() {
        let now = Instant::now();
        let mut last = now;
        let mut rate = 0.0;
        let mut seen = Vec::new();
        for _ in 0..10 {
            rate = shuttle_step(rate, 1.0, false, &mut last, now).unwrap_or(rate);
            seen.push(rate);
        }
        assert_eq!(
            seen,
            vec![1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 128.0, 128.0]
        );
    }

    #[test]
    fn a_direction_change_restarts_at_one() {
        let now = Instant::now();
        let mut last = now;
        let mut rate = shuttle_step(0.0, 1.0, false, &mut last, now).expect("start");
        rate = shuttle_step(rate, 1.0, false, &mut last, now).expect("double");
        assert_eq!(rate, 2.0);
        // Reversing from +2× is 1× the other way, not 4×.
        let back = shuttle_step(rate, -1.0, false, &mut last, now).expect("reverse");
        assert_eq!(back, 1.0);
    }

    #[test]
    fn a_held_key_is_paced_to_one_doubling_per_step() {
        let t0 = Instant::now();
        let mut last = t0;
        let rate = shuttle_step(0.0, 1.0, true, &mut last, t0).expect("start");
        assert_eq!(rate, 1.0);
        // Key repeat arrives every ~30 ms; it must not climb yet.
        assert_eq!(
            shuttle_step(rate, 1.0, true, &mut last, t0 + Duration::from_millis(30)),
            None
        );
        assert_eq!(
            shuttle_step(rate, 1.0, true, &mut last, t0 + SHUTTLE_HOLD_STEP),
            Some(2.0)
        );
    }

    /// A discrete press is never paced — that is the whole difference.
    #[test]
    fn discrete_presses_are_not_paced() {
        let t0 = Instant::now();
        let mut last = t0;
        let rate = shuttle_step(0.0, 1.0, false, &mut last, t0).expect("start");
        assert_eq!(
            shuttle_step(rate, 1.0, false, &mut last, t0 + Duration::from_millis(5)),
            Some(2.0)
        );
    }
}
