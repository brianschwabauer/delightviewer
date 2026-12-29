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
use std::sync::Arc;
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
/// `<`/`>` skip.
pub const SKIP_US: i64 = 10_000_000;
/// How far before the end a loop asks for its seek back to the start.
///
/// About two frames at 25 fps: long enough that the request is in the
/// controller's hands while the decoder is still running, short enough that
/// what is lost off the end is a frame nobody was looking at.
pub const LOOP_LEAD_US: i64 = 100_000;
/// A wrap already asked for is not asked for again inside this. The position
/// keeps reading "the end" until the seek lands, and a seek per frame while
/// that happens would be a stampede for a decision already made.
const WRAP_DEBOUNCE: Duration = Duration::from_millis(250);
/// How long the event loop stays awake for a frame it has asked for.
///
/// A seek or a step that lands on the frame already on screen republishes an
/// identical one, and a wait that can only end by *noticing a different frame*
/// never ends there — a paused viewer then wakes every 4 ms for the rest of
/// the session. Long enough to cover a cold source open (hardware-decoder
/// probe plus trial decode), short enough that a frame that never arrives
/// costs a handful of wake-ups.
const AWAIT_TIMEOUT: Duration = Duration::from_millis(500);
/// The same wait, for a live stream: the first frame is behind an RTSP
/// DESCRIBE/SETUP/PLAY negotiation with a camera, not a file open, and 500 ms
/// gives up while that is still in flight — the event loop then sleeps and
/// the connected stream paints only when something else wakes it.
const AWAIT_TIMEOUT_LIVE: Duration = Duration::from_secs(10);
/// One `↑`/`↓` step.
pub const VOLUME_STEP: f32 = 0.1;
/// How far past the source's own level `↑` will go — 200%.
///
/// A media player whose volume stops at "exactly what is in the file" has no
/// answer for a file that is simply quiet, which is most phone clips and every
/// voice memo. The mixer's soft knee (`dv-playback`'s `audio.rs`) is what
/// makes the top of this range listenable rather than square: below ~-3 dBFS a
/// boosted sample is scaled and nothing else, and only the peaks bend.
pub const VOLUME_MAX: f32 = 2.0;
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

/// **Where a `j`/`l` press starts from** — the rung the ladder is standing on,
/// or 0 for "off the ladder entirely", which is what makes the next press 1×.
///
/// One function because there are two transports in this application (a clip's
/// and a print's) and the convention is one convention: **a pause takes you off
/// the ladder**. Press `l` four times to 8×, press `k`, and `l` plays at 1×
/// again — which is what jkl has meant since the first tape machine had those
/// three keys on it, and what Brian's hands expected on 2026-08-08 when a
/// paused print resumed at 16×.
///
/// `playing` is the transport's own answer and covers every way of leaving the
/// ladder — a pause, running off the end, a frame step. **That is the whole
/// rule, and on a clip it was already right**: `Player::shuttle` has always
/// read `is_playing()`, and a driven A/B against a build without the flag below
/// resumes at 1× at every interval down to one step a frame. The bug Brian
/// found was the print's alone, which read its own stored rate and never asked
/// whether it was still running.
///
/// `off_ladder` is hardening for the one window where `playing` can lie: it is
/// reported by the controller thread, and opening a file costs that thread a
/// hardware-decoder probe and a trial decode (the window `play_pause` and
/// `pending_transport` both already exist for). A `k` and an `l` inside it
/// would both read the pre-pause state. The key that asked for the pause knows,
/// so it says so.
pub fn ladder_rung(playing: bool, rate: f64, off_ladder: bool) -> f64 {
    if off_ladder || !playing {
        0.0
    } else {
        rate
    }
}

/// How far before the end the loop asks for its wrap on a clip of
/// `duration_us` — [`LOOP_LEAD_US`], or nothing at all.
///
/// The lead is an *anticipation*, and it only means anything on a clip several
/// times longer than it. On a shorter one every position in the file is "near
/// the end", so the loop asks for a wrap once per [`WRAP_DEBOUNCE`] for as
/// long as the file is open — a seek storm on a clip that is not ending. There
/// the wrap waits for the end itself, which the end-of-stream branch of
/// [`Player::wrap_if_ending`] answers.
pub fn loop_lead(duration_us: i64) -> i64 {
    if duration_us > LOOP_LEAD_US * 4 {
        LOOP_LEAD_US
    } else {
        0
    }
}

/// **Is this the end of the file, and does the loop own it?** — the decision
/// inside [`Player::wrap_if_ending`], without the controller.
///
/// `was_playing` is the previous poll's answer and `user_paused` is "a key
/// asked for this stop". Stopped on the last frame is stopped on the last
/// frame whether the decoder ran out or somebody pressed `k` two frames early,
/// and only the key knows which — so the key is asked.
pub fn wants_wrap(
    position_us: i64,
    duration_us: i64,
    playing: bool,
    rate: f64,
    was_playing: bool,
    user_paused: bool,
) -> bool {
    if duration_us <= 0 || user_paused {
        return false;
    }
    if position_us < duration_us - loop_lead(duration_us) {
        return false;
    }
    if playing {
        rate > 0.0
    } else {
        was_playing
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
    /// `L`. Not the controller's — the app sets it on the way to the strip,
    /// for the same reason the loop itself is the app's: it belongs to the
    /// sitting and both transports wear it.
    pub looping: bool,
    /// A live stream: the strip trades its timecodes and seek bar for a LIVE
    /// badge — a position on an endless present is not a number, and a bar
    /// with no ends is not a control.
    pub live: bool,
}

/// The file the controller currently has open.
struct Active {
    path: PathBuf,
    kind: DocKind,
    has_video: bool,
    /// A live stream URL (`dv_media::is_stream_url`): the transport keeps
    /// play/pause and the volume, and every seek-shaped command is a no-op.
    live: bool,
}

/// The viewer's whole temporal-media side: a controller, the NV12→RGBA
/// converter feeding the view transform, and the bits of UI state the
/// transport owns.
pub struct Player {
    pb: Playback,
    converter: FrameConverter,
    active: Option<Active>,
    volume: f32,
    /// The *edit's* gain, as a linear multiplier, kept apart from the listening
    /// volume: one is a property of the file being written, the other is how
    /// loud this room is. The mixer hears their product.
    gain: f32,
    muted: bool,
    /// **The `k` the controller has not answered yet.** Set by every key that
    /// takes the transport off the shuttle ladder and cleared by the next
    /// `j`/`l` — see [`ladder_rung`], which is where it is read and which says
    /// why it is belt as well as braces.
    off_ladder: bool,
    last_bump: Instant,
    /// Last pointer/transport activity — the strip's auto-hide clock.
    activity_at: Instant,
    /// The frame currently converted and on screen (pts, source serial).
    shown: Option<(i64, u64)>,
    /// The identity of the *publication* that frame came from — a republished
    /// frame is a new `Arc` even when its pts and serial are the ones already
    /// on screen, which is exactly what a seek onto the current frame
    /// produces. It is what tells an arrival from a still slot.
    published: Option<usize>,
    /// A decode is expected to land shortly (a new source, a seek, a step) —
    /// until this instant. The controller publishes frames on its own thread
    /// with no callback, so this is what tells the event loop to stay awake
    /// for the next few milliseconds instead of sleeping through the frame it
    /// just asked for. It has an end ([`AWAIT_TIMEOUT`]) rather than only a
    /// clearing condition, so a frame that never visibly changes cannot leave
    /// the loop spinning.
    awaiting_until: Option<Instant>,
    /// The playhead's smoothing, so the position bar glides (see [`Playhead`]).
    playhead: Playhead,
    /// Was it playing last time the loop looked? The difference between "it
    /// ran off the end" and "somebody parked it there", which is what keeps
    /// `L` from restarting a clip that was deliberately left at its last
    /// frame.
    was_playing: bool,
    /// **A pause this application asked for**, as opposed to the controller
    /// running out of file. From position alone the two are the same thing —
    /// stopped, on the last frame — and `L` must restart one and leave the
    /// other exactly where the hand that pressed `k` put it.
    user_paused: bool,
    /// When the last wrap was asked for — see [`WRAP_DEBOUNCE`].
    wrapped_at: Option<Instant>,
    /// Muted for good, whatever the mute key says: the snapshot driver's
    /// player, which must never be heard.
    #[cfg(test)]
    silent: bool,
}

/// The playhead, interpolated between the controller's updates.
///
/// A video-only clip's position advances one *frame* at a time — 40 ms at
/// 25 fps — so a handle driven straight off it visibly hops, and the shorter
/// the clip the bigger each hop is as a fraction of the track. This carries
/// the last reported position and when it arrived, and hands the strip a
/// wall-clock interpolation between the two, capped at one observed step so a
/// stall shows as a stall rather than as a handle that keeps sailing on.
///
/// It is a *display* smoothing and nothing else: every seek, every mark and
/// every save reads [`Player::position_us`], which is the controller's own
/// answer, unsmoothed.
#[derive(Debug, Clone, Copy)]
struct Playhead {
    /// The last position the controller reported, and when it did.
    raw: i64,
    at: Instant,
    /// What was last shown, so the handle never walks backwards mid-play.
    shown: i64,
    /// The observed gap between updates — one frame, in practice.
    step_us: i64,
}

/// A jump larger than this is a seek, not playback: the smoothing restarts
/// rather than gliding across it.
const PLAYHEAD_JUMP_US: i64 = 500_000;

impl Playhead {
    fn new(now: Instant) -> Playhead {
        Playhead {
            raw: 0,
            at: now,
            shown: 0,
            step_us: 40_000,
        }
    }

    /// Fold in the controller's current position and report what to draw.
    fn update(&mut self, raw: i64, now: Instant, playing: bool, rate: f64) -> i64 {
        if raw != self.raw {
            let delta = raw - self.raw;
            if delta.abs() < PLAYHEAD_JUMP_US {
                // A slow average, so one late frame does not widen the cap.
                self.step_us = ((self.step_us * 3 + delta.abs()) / 4).clamp(1_000, 200_000);
            } else {
                // A seek: land on it exactly, and start again from there.
                self.shown = raw;
            }
            self.raw = raw;
            self.at = now;
        }
        if !playing || rate == 0.0 {
            self.shown = raw;
            return raw;
        }
        let elapsed_us = now.saturating_duration_since(self.at).as_micros() as f64;
        let target = raw + (elapsed_us * rate) as i64;
        // Never more than one frame ahead of what has actually been decoded,
        // and never backwards while running forwards (nor forwards while
        // running back) — an interpolation that reverses reads as a glitch.
        //
        // Written as two independent bounds rather than one `clamp`, because
        // the two can genuinely cross: the controller's position can step
        // *back* a little — a small correction, or the first frames after a
        // resume — while `shown` is still out ahead of it, and `clamp` panics
        // on `min > max`. The cap wins when they disagree, which lands the
        // playhead on the truth instead of killing the process.
        self.shown = if rate > 0.0 {
            let cap = raw + self.step_us;
            target.min(cap).max(self.shown.min(cap))
        } else {
            let floor = raw - self.step_us;
            target.max(floor).min(self.shown.max(floor))
        };
        self.shown
    }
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
            gain: 1.0,
            muted: false,
            off_ladder: true,
            last_bump: now,
            activity_at: now,
            shown: None,
            published: None,
            awaiting_until: None,
            playhead: Playhead::new(now),
            was_playing: false,
            user_paused: false,
            wrapped_at: None,
            #[cfg(test)]
            silent: false,
        }
    }

    /// This player, muted for good (`silent`).
    #[cfg(test)]
    pub fn silenced(mut self) -> Player {
        self.silent = true;
        self.push_mute();
        self
    }

    pub fn kind(&self) -> Option<DocKind> {
        self.active.as_ref().map(|a| a.kind)
    }

    pub fn has_video(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.has_video)
    }

    /// Is the open source a live stream? (False when nothing is open.)
    pub fn live(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.live)
    }

    /// Open `path` — paused, at the first frame. A viewer opens a file the way
    /// a quick look does: showing it, not playing it. The one exception is a
    /// live stream, which plays on open: its first frame is the present, and
    /// a paused monitor is a photograph.
    pub fn open(&mut self, path: &Path, info: &TemporalInfo, now: Instant) {
        if self.active.as_ref().is_some_and(|a| a.path == path) {
            return;
        }
        let live = dv_media::is_stream_url(path);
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
            live,
        );
        // No `set_rate(1.0)` here, however tempting: dv-playback's `SetRate`
        // *starts playback* as a side effect, and `SetSource` already resets
        // the rate to 1×. Calling it would auto-play every file that was
        // opened to be looked at.
        self.active = Some(Active {
            path: path.to_path_buf(),
            kind: info.kind,
            has_video: info.has_video,
            live,
        });
        self.activity_at = now;
        self.shown = None;
        self.published = None;
        self.await_frame();
        // A new file is a new ladder — `SetSource` puts the controller's rate
        // back to 1× and the viewer must not think it is still at 8×.
        self.off_ladder = true;
        self.playhead = Playhead::new(now);
        self.was_playing = false;
        self.user_paused = false;
        self.wrapped_at = None;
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
        self.published = None;
        self.awaiting_until = None;
        if self.active.take().is_some() {
            self.pb.pause();
            self.pb.clear_source();
        }
        self.converter.clear(renderer);
    }

    /// The controller's own answer, unsmoothed — what every seek, mark and
    /// save is computed from.
    pub fn position_us(&self) -> i64 {
        self.pb.position_us()
    }

    pub fn state(&self) -> TransportState {
        TransportState {
            position_us: self.pb.position_us(),
            duration_us: self.pb.duration_us(),
            playing: self.pb.is_playing(),
            rate: self.pb.rate(),
            muted: self.muted,
            volume: self.volume,
            looping: false,
            live: self.live(),
        }
    }

    /// The state to *draw*: the same thing, with the playhead interpolated
    /// between decoded frames so the handle glides instead of hopping.
    pub fn state_at(&mut self, now: Instant) -> TransportState {
        let mut state = self.state();
        let shown = self
            .playhead
            .update(state.position_us, now, state.playing, state.rate);
        // Only clamp to a duration there is one of — a container with no
        // duration header reports 0, and clamping to it would peg the readout
        // to 00:00 for the whole file.
        state.position_us = if state.duration_us > 0 {
            shown.clamp(0, state.duration_us)
        } else {
            shown.max(0)
        };
        state
    }

    pub fn is_playing(&self) -> bool {
        self.active.is_some() && self.pb.is_playing()
    }

    /// True while a requested frame has not arrived yet.
    pub fn awaiting_frame(&self) -> bool {
        self.awaiting_until
            .is_some_and(|until| Instant::now() < until)
    }

    /// Stay awake for the frame just asked for — a source, a seek, a step.
    /// Audio-only has no frame coming, so it never waits for one.
    fn await_frame(&mut self) {
        let timeout = if self.live() {
            AWAIT_TIMEOUT_LIVE
        } else {
            AWAIT_TIMEOUT
        };
        self.awaiting_until = self.has_video().then(|| Instant::now() + timeout);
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
        // The *publication*, not the picture: a seek onto the frame already on
        // screen — `[` at 0, `,` on the first frame, `.` on the last — arrives
        // as a new `Arc` carrying the same pts and serial, and a wait that
        // only ends on a changed key never ends for it.
        let published = Arc::as_ptr(&frame) as usize;
        if self.shown != Some(key) || self.published != Some(published) {
            self.shown = Some(key);
            self.published = Some(published);
            self.awaiting_until = None;
        }
        Some(
            self.converter
                .convert(device, queue, renderer, &frame, grade),
        )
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
        // One command, resolved on the controller thread — *not* a local
        // `if is_playing() { pause } else { play }`.
        //
        // `is_playing` reports what the controller last processed, not what it
        // has been asked to do, and opening a file costs it a hardware-decoder
        // probe and a trial decode. A second press inside that window read the
        // stale `false` and sent a second play, so the key did nothing.
        //
        // The two policies this used to apply itself — resume at 1× after
        // shuttling, restart from the top when parked at the end — already live
        // in the controller's own play handling, where they apply to every
        // route into playing rather than to this one key.
        self.pb.toggle_play();
        // **Either way this key went, it is a step off the shuttle ladder.**
        // Paused, the next `l` starts again at 1×; resumed, the controller's
        // own `Play` has already put the rate back to 1× — so one line covers
        // a toggle whose direction this thread deliberately does not know.
        self.off_ladder = true;
        // And for the loop, the same key going either way is the same claim:
        // wherever the playhead is left, a *hand* left it there. A toggle that
        // resumed clears this again the moment the transport is seen running
        // short of the end (see [`Self::wrap_if_ending`]) — which is the one
        // reading that cannot be the pre-command state.
        self.user_paused = true;
        // The clock is the audio clock while audio is audible (§4.4), so this
        // line is also the evidence that the cpal stream is running. It records
        // the position the key was pressed at; which way the toggle went is the
        // controller's answer, a moment later.
        log::info!(
            "t+{:>6.1}ms  playback-toggled  at {} µs",
            crate::since_start_ms(),
            self.pb.position_us()
        );
    }

    pub fn shuttle(&mut self, dir: f64, held: bool, now: Instant) {
        self.note_activity(now);
        // A live stream plays at the world's rate: there is no footage ahead
        // to shuttle through and none behind worth decoding backwards.
        if self.live() {
            return;
        }
        let current = ladder_rung(self.pb.is_playing(), self.pb.rate(), self.off_ladder);
        self.off_ladder = false;
        // A shuttle is an unambiguous "run it": whatever pause was parked here
        // is over, and the loop owns the end of the file again.
        self.user_paused = false;
        let mut landed = current;
        if let Some(next) = shuttle_step(current, dir, held, &mut self.last_bump, now) {
            landed = dir * next;
            self.pb.set_rate(landed);
        }
        self.pb.play();
        // The rate is logged rather than read back, for `play_pause`'s reason:
        // `pb.rate()` is what the controller last *processed*, and this is what
        // it has just been asked for. A driven run (§8) asserts the ladder from
        // this line — it is the only place a clip's rung is stated.
        log::info!(
            "t+{:>6.1}ms  playback-shuttle  {landed}×  at {} µs",
            crate::since_start_ms(),
            self.pb.position_us()
        );
    }

    /// **The loop's wrap** (`L`), asked every frame while the loop is on.
    ///
    /// It is *anticipated*, not reacted to. The controller's own answer to
    /// running out of file is to pause and clamp to the duration
    /// (`dv-playback`'s `service_video`), so a loop built on noticing that is
    /// a loop with the stop inside it: the audio ring drains, the decoder
    /// retires its want, and the restart is a cold seek from a standstill —
    /// audible as a gap and visible as a held frame. Asking for the seek a
    /// couple of frames early ([`LOOP_LEAD_US`]) means the request is already
    /// in flight while the pipeline is still running, and the join is the same
    /// seek-while-playing that a `[` is.
    ///
    /// The second branch is the belt: a stall, or a shuttle rate that steps
    /// clean over the lead, can put the end past us before this is asked. Then
    /// the controller has already stopped and the wrap is a restart — but only
    /// if it was *playing* last time we looked and no key asked for the stop,
    /// because a clip parked on its last frame by a `]`, a `,` or a `k` a
    /// frame from the end is a clip somebody put there on purpose.
    pub fn wrap_if_ending(&mut self, now: Instant) -> bool {
        let playing = self.pb.is_playing();
        let was = std::mem::replace(&mut self.was_playing, playing);
        let duration = self.pb.duration_us();
        if self.active.is_none() || duration <= 0 {
            return false;
        }
        let position = self.pb.position_us();
        // Running, and nowhere near the end: whatever pause a key last asked
        // for has been answered and overtaken. This is the one reading of
        // `is_playing` a pause cannot still be in flight behind — the pause
        // would have left the playhead where it stopped it, up at the end.
        if playing && position < duration - loop_lead(duration) {
            self.user_paused = false;
        }
        if self
            .wrapped_at
            .is_some_and(|at| now.saturating_duration_since(at) < WRAP_DEBOUNCE)
        {
            return false;
        }
        if !wants_wrap(
            position,
            duration,
            playing,
            self.pb.rate(),
            was,
            self.user_paused,
        ) {
            return false;
        }
        self.wrapped_at = Some(now);
        self.seek_to(0);
        if !playing {
            self.pb.play();
            self.was_playing = true;
        }
        true
    }

    pub fn skip(&mut self, delta_us: i64, now: Instant) {
        self.note_activity(now);
        self.seek_to(self.pb.position_us() + delta_us);
    }

    /// `[` / `]` — a single file's "edges" are its start and its end.
    pub fn seek_edge(&mut self, end: bool, now: Instant) {
        self.note_activity(now);
        // A live stream's only edge is the present, which is where it already
        // is — and `[` computed against a 0 duration would be a real seek to 0.
        if self.live() {
            return;
        }
        let to = if end {
            (self.pb.duration_us() - 40_000).max(0)
        } else {
            0
        };
        self.seek_to(to);
    }

    pub fn step(&mut self, frames: i64, now: Instant) {
        self.note_activity(now);
        // No frame grid to step on a live source; `,`/`.` would only pause it.
        if self.live() {
            return;
        }
        if self.pb.is_playing() {
            self.pb.pause();
        }
        // A frame step is a pause with a destination, so it leaves the ladder
        // for `play_pause`'s reason and by the same one line.
        self.off_ladder = true;
        // A step parks the playhead on purpose, the last frame included.
        self.user_paused = true;
        self.await_frame();
        self.pb.step(frames);
    }

    pub fn seek_to(&mut self, us: i64) {
        // The last line of the seek-shaped commands: a live stream has no
        // positions, whoever asked.
        if self.live() {
            return;
        }
        let dur = self.pb.duration_us();
        self.await_frame();
        // **An unknown duration is not a duration of zero.** A container with
        // no duration header reports 0, and clamping into `0..=0` pinned every
        // skip, chapter, `]` and scrub to the head of the file. Ask for the
        // target instead; running out of file is the decoder's own answer, and
        // it gives it at EOF whether or not the header knew where that was.
        let to = if dur > 0 { us.clamp(0, dur) } else { us.max(0) };
        self.pb.seek(to);
    }

    /// Seek to a fraction of the duration — the waveform's click/drag (§4.6).
    pub fn seek_fraction(&mut self, f: f32, now: Instant) {
        self.note_activity(now);
        let dur = self.pb.duration_us();
        // A fraction of an unknown length is not a position, and a track whose
        // ends mean nothing is better left alone than answered with a jump to
        // zero.
        if dur <= 0 {
            return;
        }
        self.seek_to((f.clamp(0.0, 1.0) as f64 * dur as f64) as i64);
    }

    pub fn toggle_mute(&mut self, now: Instant) -> bool {
        self.note_activity(now);
        self.muted = !self.muted;
        self.push_mute();
        self.muted
    }

    /// The mute, as the mixer is to apply it.
    fn push_mute(&self) {
        #[cfg(test)]
        let muted = self.muted || self.silent;
        #[cfg(not(test))]
        let muted = self.muted;
        self.pb.set_muted(muted);
    }

    /// The edit's gain, as a linear multiplier. Applied to what you hear so a
    /// gain nudge in edit mode is audible immediately — the same rule the grade
    /// follows, where the preview *is* the edit.
    pub fn set_gain(&mut self, gain: f32) {
        if (self.gain - gain).abs() < 1e-4 {
            return;
        }
        self.gain = gain.max(0.0);
        self.push_volume();
    }

    fn push_volume(&mut self) {
        // The *edit's* gain and the listening level are one number to the
        // mixer. Both may sit above unity now, and the mixer's soft knee is
        // what keeps their product from squaring off against the rail — but
        // the file is still where an edit's gain really lives, so a clip
        // written at +12 dB is written in full whatever this preview does.
        self.pb
            .set_volume((self.volume * self.gain).clamp(0.0, VOLUME_MAX));
    }

    pub fn nudge_volume(&mut self, delta: f32, now: Instant) -> f32 {
        self.note_activity(now);
        self.volume = (self.volume + delta).clamp(0.0, VOLUME_MAX);
        self.push_volume();
        // Nudging the volume up is also how you unmute — a level nobody can
        // hear because of a mute they forgot about is a bug report.
        if self.muted && delta > 0.0 {
            self.muted = false;
            self.push_mute();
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

    /// **A pause takes you off the ladder**, on a clip exactly as on a print
    /// (2026-08-08). The rung is what a `j`/`l` doubles, so a rung of zero is
    /// what makes the next press 1× — and every way of stopping reports one.
    #[test]
    fn a_pause_puts_the_ladder_back_on_its_bottom_rung() {
        // Playing along at 8×, `l` doubles: nothing here changed.
        assert_eq!(ladder_rung(true, 8.0, false), 8.0);
        assert_eq!(ladder_rung(true, -4.0, false), -4.0);
        // Stopped — paused, stepped, run off the end — is off the ladder, and
        // whatever rate the controller is still carrying is not a rung.
        assert_eq!(ladder_rung(false, 8.0, false), 0.0);
        // **And the flag is the window `playing` cannot cover.** The pause is
        // processed on the controller thread and leaves the rate where it was,
        // so a `k` and an `l` inside a busy stretch — opening a file — can both
        // read `playing == true` at 8×. The key that asked for the pause is the
        // one that knows.
        assert_eq!(ladder_rung(true, 8.0, true), 0.0);
        // A rung of zero is a fresh ladder in either direction — which is what
        // makes `j` after a pause run at 1× backwards rather than at 16×.
        let now = Instant::now();
        let mut last = now;
        let off = ladder_rung(true, 8.0, true);
        assert_eq!(shuttle_step(off, 1.0, false, &mut last, now), Some(1.0));
        assert_eq!(shuttle_step(off, -1.0, false, &mut last, now), Some(1.0));
        assert_eq!(
            shuttle_step(ladder_rung(true, 8.0, false), 1.0, false, &mut last, now),
            Some(16.0),
            "and an uninterrupted ladder still doubles"
        );
    }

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

    /// The playhead glides between the frames the controller publishes — the
    /// whole point, since a 25 fps clip only moves its position four times in
    /// the ten frames the strip draws in the same interval.
    #[test]
    fn the_playhead_interpolates_between_decoded_frames() {
        let t0 = Instant::now();
        let mut p = Playhead::new(t0);
        // Two frames 40 ms apart, so the step is learned.
        p.update(0, t0, true, 1.0);
        p.update(40_000, t0 + Duration::from_millis(40), true, 1.0);
        // Half a frame later the handle is *between* the two, not on either.
        let mid = p.update(40_000, t0 + Duration::from_millis(60), true, 1.0);
        assert!(mid > 40_000 && mid < 80_000, "{mid}");
        // …and it never runs more than one frame past what has been decoded,
        // however long the next one takes to arrive.
        let stalled = p.update(40_000, t0 + Duration::from_secs(2), true, 1.0);
        assert!(stalled <= 40_000 + p.step_us, "{stalled}");
    }

    /// Paused, it is exactly the controller's answer; seeking lands on the
    /// target rather than sliding to it; and it never walks backwards.
    #[test]
    fn the_playhead_is_exact_when_it_matters() {
        let t0 = Instant::now();
        let mut p = Playhead::new(t0);
        assert_eq!(p.update(1_234_567, t0, false, 1.0), 1_234_567);
        // A seek is a jump, not playback: no interpolation across it.
        p.update(0, t0, true, 1.0);
        p.update(20_000, t0 + Duration::from_millis(20), true, 1.0);
        let after_seek = p.update(9_000_000, t0 + Duration::from_millis(21), true, 1.0);
        assert!(after_seek >= 9_000_000, "{after_seek}");
        assert!(after_seek < 9_100_000, "{after_seek}");
        // Running forwards, the shown position is monotonic.
        let mut last = after_seek;
        for ms in 22..40 {
            let now = t0 + Duration::from_millis(ms);
            let shown = p.update(9_000_000, now, true, 1.0);
            assert!(shown >= last, "{shown} < {last}");
            last = shown;
        }
    }

    /// The controller's position can step **back** a little without that being
    /// a seek — a correction, or the first frames after a resume — while the
    /// interpolation is still out ahead of it. That crossed the two bounds of
    /// what used to be one `clamp`, and `clamp` panics on `min > max`: playing
    /// a clip killed the process. The cap wins now.
    #[test]
    fn a_small_backwards_correction_does_not_panic() {
        let t0 = Instant::now();
        let mut p = Playhead::new(t0);
        p.update(0, t0, true, 1.0);
        p.update(40_000, t0 + Duration::from_millis(40), true, 1.0);
        // Glide out ahead of the decoded frame…
        let ahead = p.update(40_000, t0 + Duration::from_millis(70), true, 1.0);
        assert!(ahead > 40_000, "{ahead}");
        // …then have the controller answer with something *earlier*, by less
        // than a seek's worth.
        let back = p.update(20_000, t0 + Duration::from_millis(71), true, 1.0);
        assert!(back <= 20_000 + p.step_us, "{back}");
        // The same, running backwards under a reverse shuttle.
        let mut p = Playhead::new(t0);
        p.update(1_000_000, t0, true, -2.0);
        p.update(960_000, t0 + Duration::from_millis(40), true, -2.0);
        let behind = p.update(960_000, t0 + Duration::from_millis(70), true, -2.0);
        let forward = p.update(1_000_000, t0 + Duration::from_millis(71), true, -2.0);
        assert!(forward >= 1_000_000 - p.step_us, "{behind} then {forward}");
    }

    /// **A `k` two frames from the end is not "it ran off the end".** The loop
    /// used to read the two the same way — stopped, up at the end, playing a
    /// moment ago — and restarted a clip the hand had just parked.
    #[test]
    fn a_user_pause_at_the_end_is_not_the_end_of_the_file() {
        let dur = 10_000_000;
        let at_end = dur - 20_000;
        // Ran out of file: it was playing last poll and nothing asked it to
        // stop, so the loop takes it.
        assert!(wants_wrap(at_end, dur, false, 1.0, true, false));
        // The same position, the same instant — but a key asked for the stop.
        assert!(!wants_wrap(at_end, dur, false, 1.0, true, true));
        // And a pause that arrives before the controller has processed it
        // (still reporting `playing`) is refused by the same flag.
        assert!(!wants_wrap(at_end, dur, true, 1.0, true, true));
        // Parked at the end by a `]` — stopped last poll too — stays parked.
        assert!(!wants_wrap(at_end, dur, false, 1.0, false, false));
        // Playing through the lead still wraps, and a reverse shuttle at the
        // end never does.
        assert!(wants_wrap(at_end, dur, true, 1.0, true, false));
        assert!(!wants_wrap(at_end, dur, true, -2.0, true, false));
        // Short of the lead is not the end at all.
        let short = dur - LOOP_LEAD_US - 1;
        assert!(!wants_wrap(short, dur, true, 1.0, true, false));
    }

    /// A clip shorter than the lead is "ending" at every position in it, which
    /// used to fire a seek every debounce tick for as long as it was open.
    #[test]
    fn a_clip_shorter_than_the_lead_does_not_storm() {
        assert_eq!(loop_lead(10_000_000), LOOP_LEAD_US);
        assert_eq!(loop_lead(LOOP_LEAD_US * 4 + 1), LOOP_LEAD_US);
        assert_eq!(loop_lead(LOOP_LEAD_US * 4), 0);
        assert_eq!(loop_lead(60_000), 0);
        // 60 ms of file: the head of it is not the end of it, and the wrap
        // waits for the end itself.
        let dur = 60_000;
        assert!(!wants_wrap(0, dur, true, 1.0, true, false));
        assert!(!wants_wrap(dur - 1, dur, true, 1.0, true, false));
        assert!(wants_wrap(dur, dur, false, 1.0, true, false));
        // …and a file of no length at all is never wrapped.
        assert!(!wants_wrap(0, 0, true, 1.0, true, false));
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
