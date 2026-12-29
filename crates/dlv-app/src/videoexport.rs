//! Video and audio saves (§4.5, §6 M5) — the frame walk, the ffmpeg argument
//! builders, and the keyframe-snapped stream copy.
//!
//! **The M5 spike, decided: the fallback.** §4.5 opens M5 on "can `dv-export`
//! be driven with a minimal in-memory project?" — and the answer is *yes, and
//! it still is not the right tool*. `dv_export::run_export` takes
//! `ExportInput { segments, mix, graphics }` and an `ExportPlan`, all plain
//! in-memory structs; there is no `.dv` SQLite file anywhere in its path, and
//! trim + cuts fall straight out of a `Vec<dv_playback::Segment>` with the
//! grade in `SegmentFx.grade` (M4's handoff was right about that part). What
//! kills it for a *viewer* is three things the engine has frozen:
//!
//! 1. **It only writes mp4.** `Preset` is `{H264, H265, Av1, AudioM4a}` and
//!    the muxer is a literal `-f mp4` / `-f ipod`. §6 M5 wants webm out of a
//!    webm, and adding a preset means changing delightvideo's §10 contract for
//!    the viewer's benefit.
//! 2. **It rewrites the audio.** Every job renders the §5 mix offline —
//!    ebur128 loudness normalization to −14 LUFS, a limiter, micro-fades —
//!    then re-encodes to AAC. Trimming a clip in a quick look must not
//!    silently change how it sounds.
//! 3. **It costs five dependencies** (anyhow, crossbeam-channel, parking_lot,
//!    ebur128 and a direct `wgpu`) to reach a frame walk the viewer already
//!    has half of.
//!
//! The fallback §4.5 specifies is also the *more* WYSIWYG of the two, and
//! that is the deciding argument. `video.rs` already runs
//! `dv_playback::frame_shader::FRAME_WGSL` with `FrameUniforms` to make the
//! frame that is on screen; this module runs the same shader with the same
//! uniform values — grade from `set_grade`, crop from `set_window` — on the
//! **same wgpu device**, cloned out of `Gfx`. The exported pixels are not
//! "computed the same way" as the preview's; they come out of the same
//! pipeline object on the same adapter.
//!
//! **Audio is ffmpeg's.** Rather than decoding and re-rendering it, the source
//! file goes in as a second input and an `atrim`/`concat` filter chain keeps
//! exactly the segments the video walk kept. One re-encode, no resampling
//! decisions, and the audio of a trim-only save is the audio of the source.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use dlv_doc::edit::{Annot, Rect};
use dlv_doc::grade::GradeParams;
use dlv_doc::trim::{self, Range};

pub mod render;

/// What the file is being written as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Mp4,
    Webm,
    /// Audio-only output; the codec decides the extension.
    Audio(AudioOnly),
}

/// The audio-only containers a trimmed audio file can come back as (§6 M5).
/// Each one keeps the source's own format where the source has one this build
/// of ffmpeg can write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioOnly {
    M4a,
    Mp3,
    Opus,
    Flac,
    Wav,
}

impl AudioOnly {
    pub fn ext(self) -> &'static str {
        match self {
            AudioOnly::M4a => "m4a",
            AudioOnly::Mp3 => "mp3",
            AudioOnly::Opus => "opus",
            AudioOnly::Flac => "flac",
            AudioOnly::Wav => "wav",
        }
    }

    /// The quality dial this codec offers: its value at the **worst** end of
    /// the slider, its value at the **best** end, and the default — which is
    /// the setting `s` writes and the one the slider marks.
    ///
    /// The numbers mean different things per codec (kilobits for AAC and
    /// Opus, LAME's `-q:a` for MP3, where *lower* is better) and the ranges
    /// are the useful ones rather than the codec's own extremes. `None` for
    /// the lossless pair: there is nothing to trade.
    pub fn quality_range(self) -> Option<(u8, u8, u8)> {
        match self {
            // 255 rather than 256 only because a `u8` stops there; nobody can
            // hear the kilobit.
            AudioOnly::M4a => Some((64, 255, 192)),
            // LAME V6 → V0. V2 is transparent to most ears and half the size
            // of V0, which is why it is the default.
            AudioOnly::Mp3 => Some((6, 0, 2)),
            // Opus is efficient enough that its worst offered end is still a
            // decent listen, and its best goes past what AAC does.
            AudioOnly::Opus => Some((48, 192, 128)),
            AudioOnly::Flac | AudioOnly::Wav => None,
        }
    }

    pub fn default_quality(self) -> u8 {
        self.quality_range().map(|(_, _, d)| d).unwrap_or(0)
    }

    /// `-c:a` plus its quality flags.
    fn codec_args(self, q: u8) -> Vec<String> {
        // Clamped into this codec's own dial, whichever way it runs — the same
        // guard the video crf has, and for the same reason: a number that came
        // from another codec's slider does not mean the same thing here.
        let q = match self.quality_range() {
            Some((worst, best, _)) => q.clamp(worst.min(best), worst.max(best)),
            None => q,
        };
        match self {
            AudioOnly::M4a => vec!["-c:a".into(), "aac".into(), "-b:a".into(), format!("{q}k")],
            AudioOnly::Mp3 => vec![
                "-c:a".into(),
                "libmp3lame".into(),
                "-q:a".into(),
                q.to_string(),
            ],
            AudioOnly::Opus => vec![
                "-c:a".into(),
                "libopus".into(),
                "-b:a".into(),
                format!("{q}k"),
            ],
            AudioOnly::Flac => vec!["-c:a".into(), "flac".into()],
            AudioOnly::Wav => vec!["-c:a".into(), "pcm_s16le".into()],
        }
    }

    /// The explicit muxer — the engine writes to a `.part` path, so ffmpeg
    /// cannot infer the format from the extension.
    fn muxer(self) -> &'static str {
        match self {
            AudioOnly::M4a => "ipod",
            AudioOnly::Mp3 => "mp3",
            AudioOnly::Opus => "opus",
            AudioOnly::Flac => "flac",
            AudioOnly::Wav => "wav",
        }
    }

    /// The output format that keeps `source`'s own kind. Anything exotic
    /// lands on m4a, which every player opens.
    pub fn same_as(source: &Path) -> AudioOnly {
        match source
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref()
        {
            Some("mp3") => AudioOnly::Mp3,
            Some("opus") | Some("ogg") | Some("oga") => AudioOnly::Opus,
            Some("flac") => AudioOnly::Flac,
            Some("wav") => AudioOnly::Wav,
            _ => AudioOnly::M4a,
        }
    }
}

impl Container {
    pub fn ext(self) -> &'static str {
        match self {
            Container::Mp4 => "mp4",
            Container::Webm => "webm",
            Container::Audio(a) => a.ext(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Container::Mp4 => "mp4",
            Container::Webm => "webm",
            Container::Audio(a) => a.ext(),
        }
    }

    /// The container that keeps `source`'s own kind (§4.5: `s` saves as what
    /// it opened). webm stays webm; everything else a viewer opens is written
    /// as mp4, which is what "same container, exact cut" means in practice.
    pub fn same_as(source: &Path) -> Container {
        match source
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref()
        {
            Some("webm") => Container::Webm,
            _ => Container::Mp4,
        }
    }

    fn muxer(self) -> &'static str {
        match self {
            Container::Mp4 => "mp4",
            Container::Webm => "webm",
            Container::Audio(a) => a.muxer(),
        }
    }

    /// The crf scale this container's video codec runs on: the best value
    /// worth offering, the worst, and the default. **Lower is better in both**,
    /// on scales that are not the same one — 18 in H.264 and 31 in VP9 are
    /// roughly the same picture, which is exactly why the dialog shows a
    /// slider rather than the number.
    ///
    /// The ends are the useful ends, not the codec's own: x264 goes to 0
    /// (lossless, enormous) and 51 (unwatchable), and neither is a thing a
    /// quick look should let you reach for by dragging.
    pub fn crf_range(self) -> Option<(u8, u8, u8)> {
        match self {
            Container::Mp4 => Some((14, 32, 18)),
            Container::Webm => Some((20, 45, 31)),
            Container::Audio(_) => None,
        }
    }

    /// The default crf, or 0 for a container with no video in it.
    pub fn default_crf(self) -> u8 {
        self.crf_range().map(|(_, _, d)| d).unwrap_or(0)
    }

    /// `-c:v` and quality. **crf 18, preset medium** for H.264 by default:
    /// `crf` is what decides how it looks and 18 is delightvideo's own number,
    /// while `preset` only trades encode time for file size. `slow` is the
    /// right call for a finished cut and the wrong one for a quick look, where
    /// the save is something you are waiting on — `medium` is ~2.5× faster for
    /// a few per cent of size at identical quality.
    fn video_codec_args(self, crf: u8) -> Vec<String> {
        // Clamped into *this* container's own scale: 18 means "very good" in
        // H.264 and "better than anything worth asking VP9 for" in VP9, so a
        // number that arrived from the other codec's slider must not be passed
        // through as if it meant the same thing.
        let crf = match self.crf_range() {
            Some((best, worst, _)) => crf.clamp(best, worst),
            None => crf,
        };
        let crf = crf.to_string();
        match self {
            Container::Mp4 => vec![
                "-c:v".into(),
                "libx264".into(),
                "-crf".into(),
                crf,
                "-preset".into(),
                "medium".into(),
                "-pix_fmt".into(),
                "yuv420p".into(),
            ],
            // VP9's crf runs on a different scale; 31 is libvpx's own
            // "visually lossless-ish" recommendation for constant quality, and
            // `-b:v 0` is what makes `-crf` mean constant quality at all.
            Container::Webm => vec![
                "-c:v".into(),
                "libvpx-vp9".into(),
                "-crf".into(),
                crf,
                "-b:v".into(),
                "0".into(),
                "-row-mt".into(),
                "1".into(),
                "-deadline".into(),
                "good".into(),
                "-cpu-used".into(),
                "2".into(),
                "-pix_fmt".into(),
                "yuv420p".into(),
            ],
            Container::Audio(_) => Vec::new(),
        }
    }

    /// The codec arguments a **turntable** (§6 M14) is written with: this
    /// container's own, at its own default quality. A turntable offers no
    /// quality row — it is a short synthetic clip of a matcap render, and there
    /// is nothing about it that wants a different opinion from the one `s`
    /// already has about a clip.
    pub fn turntable_codec_args(self) -> Vec<String> {
        self.video_codec_args(self.default_crf())
    }

    /// A video container's soundtrack is not a setting the dialog offers —
    /// the audio row there is keep-or-drop, and a clip's sound riding along at
    /// a fixed good bitrate is what "same file, trimmed" means. Only an
    /// audio-*only* save has a quality to pick.
    fn audio_codec_args(self, q: u8) -> Vec<String> {
        match self {
            Container::Mp4 => ["-c:a", "aac", "-b:a", "192k"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            Container::Webm => ["-c:a", "libopus", "-b:a", "128k"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            Container::Audio(a) => a.codec_args(q),
        }
    }

    /// The audio quality this container defaults to, for the saves that do not
    /// ask (`s`, `Ctrl`+`s`).
    pub fn default_audio_quality(self) -> u8 {
        match self {
            Container::Audio(a) => a.default_quality(),
            _ => 0,
        }
    }
}

/// Exact re-encode (`s`/`S`) or keyframe-snapped stream copy (`C`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Exact,
    StreamCopy,
}

/// One video or audio save, fully described. Built on the event loop from the
/// [`EditDoc`](dlv_doc::edit::EditDoc) and handed to the worker as a value, so
/// editing on while a save runs cannot change what is being written.
pub struct Plan {
    pub src: PathBuf,
    pub dest: PathBuf,
    /// Kept ranges in source microseconds, from `dlv_doc::trim::kept_segments`.
    pub segments: Vec<Range>,
    pub duration_us: i64,
    pub crop: Option<Rect>,
    /// The rotation and flips the edit asks for (§6 M15).
    ///
    /// **Not an ffmpeg filter.** `transpose`/`hflip` on the encoder's side would
    /// turn the frames *after* the walk had drawn the annotations into them, and
    /// the annotations are stored in the grid that was on screen — the turned
    /// one — so they would come out mirrored and sideways on a picture that was
    /// upright. It is applied where the still bake applies it instead: to the
    /// pixels, before anything is drawn on them (`walk`).
    pub orient: dlv_doc::Orientation,
    pub grade: GradeParams,
    /// The annotations, each with the stretch of **source** time it is on
    /// screen for. The walk draws the ones whose window covers each decoded
    /// frame's own pts, which is why trim and cuts need no special case: a
    /// frame that survives them arrives here carrying its original timestamp,
    /// so the file shows exactly what the preview showed at that moment.
    pub annots: Vec<Annot>,
    /// Source frame size, in pixels.
    pub source_size: (u32, u32),
    /// Source frame rate as a rational, for the rawvideo input.
    pub fps: (u32, u32),
    pub has_video: bool,
    /// Whether the output carries sound at all: the source has some **and**
    /// the save was not muted. A muted save clears it, which drops the audio
    /// from the re-encode and adds `-an` to the stream copy.
    pub has_audio: bool,
    /// The edit's audio gain in decibels; `0.0` leaves the sound alone.
    pub gain_db: f32,
    pub container: Container,
    /// The video codec's constant-quality number, on whichever scale the
    /// container's codec uses ([`Container::crf_range`]). Meaningless for an
    /// audio-only save and for a stream copy, neither of which encodes a frame.
    pub video_crf: u8,
    /// The audio codec's quality setting, on whichever dial the container's
    /// codec uses ([`AudioOnly::quality_range`]). Only an audio-only save
    /// reads it.
    pub audio_q: u8,
    pub mode: Mode,
}

impl Plan {
    /// The frame's size **as it is on screen** — the source through the edit's
    /// rotation. This is the grid the crop rectangle and every annotation are
    /// measured in, so it is the grid all the arithmetic below starts from.
    pub fn display_size(&self) -> (u32, u32) {
        let (w, h) = self.source_size;
        self.orient.apply_to_size(w.max(1), h.max(1))
    }

    /// The integer pixel rect the crop selects out of the **display** grid, or
    /// the whole frame.
    pub fn crop_pixels(&self) -> (u32, u32, u32, u32) {
        let (w, h) = self.display_size();
        match self.crop {
            Some(r) => r.to_pixels(w, h),
            None => (0, 0, w, h),
        }
    }

    /// The output frame size: the crop, rounded **down** to even in both axes
    /// because yuv420p has no odd dimensions and a filter that silently pads
    /// one would put a green line down the edge of the picture.
    pub fn output_size(&self) -> (u32, u32) {
        let (_, _, w, h) = self.crop_pixels();
        (w.max(2) & !1, h.max(2) & !1)
    }

    /// The size the **shader** renders, which is [`Plan::output_size`] before the
    /// turn: a quarter turn swaps the axes, and the rotation happens on the way
    /// out of the shader rather than inside it. Even in both axes for the same
    /// reason the output is, because it is the same two numbers.
    pub fn render_size(&self) -> (u32, u32) {
        let (w, h) = self.output_size();
        match self.orient.swaps_axes() {
            true => (h, w),
            false => (w, h),
        }
    }

    /// The source-UV window the frame shader samples — `set_window`'s
    /// `[off_x, off_y, scale_x, scale_y]`. This is the one line M4's handoff
    /// predicted, and it is why the exported frame is the previewed frame.
    ///
    /// The crop is in display space and the shader samples the *source*, so the
    /// rectangle is taken back through the rotation here — two corners through
    /// `Orientation::source_uv`, min-first, which is exact because a quarter
    /// turn maps a box to a box. Cropping the source and then turning it lands
    /// the same pixels as turning it and then cropping, which is what makes the
    /// order the walk uses invisible.
    pub fn window(&self) -> [f32; 4] {
        let (dw, dh) = self.display_size();
        let (x, y, _, _) = self.crop_pixels();
        let (w, h) = self.output_size();
        let corner = |cx: u32, cy: u32| {
            self.orient
                .source_uv(cx as f32 / dw.max(1) as f32, cy as f32 / dh.max(1) as f32)
        };
        let (u0, v0) = corner(x, y);
        let (u1, v1) = corner(x + w, y + h);
        [u0.min(u1), v0.min(v1), (u1 - u0).abs(), (v1 - v0).abs()]
    }

    /// The annotations on screen at `pts_us`, in drawing order.
    pub fn annots_at(&self, pts_us: i64) -> Vec<&dlv_doc::edit::AnnotOp> {
        self.annots
            .iter()
            .filter(|a| a.visible_at(Some(pts_us)))
            .map(|a| &a.op)
            .collect()
    }

    pub fn kept_us(&self) -> i64 {
        self.segments.iter().map(|(a, b)| b - a).sum()
    }

    /// Frames the walk expects to write — the progress denominator.
    pub fn expected_frames(&self) -> u64 {
        let (num, den) = self.fps;
        let fps = num.max(1) as f64 / den.max(1) as f64;
        ((self.kept_us() as f64 / 1e6) * fps).round().max(1.0) as u64
    }

    /// Does the whole source survive? Then there is nothing to filter and the
    /// audio can be mapped straight through.
    fn is_whole(&self) -> bool {
        matches!(self.segments.as_slice(), [(0, b)] if *b >= self.duration_us)
    }
}

/// Microseconds as ffmpeg wants them on a filter or an `-ss`: seconds with
/// six decimal places, never scientific notation.
pub fn secs(us: i64) -> String {
    format!("{:.6}", us.max(0) as f64 / 1e6)
}

/// The `atrim`/`concat`/`volume` chain that keeps `segments` of input stream
/// `input` at `gain_db`, producing `[aout]`. `None` when neither the duration
/// nor the level is being changed — an empty `segments` means "keep all of it".
///
/// `asetpts=N/SR/TB` after each `atrim` is what makes `concat` join them: an
/// `atrim`ed stream keeps its original timestamps, and concatenating two
/// streams that both start at 2 s produces two seconds of silence.
///
/// The gain rides on the end of the same chain rather than in a separate `-af`:
/// `-filter_complex` and `-af` cannot both feed one output, so a gain-only save
/// still builds a chain — one with nothing in it but the gain.
pub fn audio_filter(segments: &[Range], input: usize, gain_db: f32) -> Option<String> {
    if segments.is_empty() && gain_db == 0.0 {
        return None;
    }
    let mut parts = Vec::with_capacity(segments.len() + 2);
    // The pad the gain reads, and — with no gain — the chain's own output.
    let last = if gain_db == 0.0 { "aout" } else { "acut" };
    match segments.len() {
        // Gain only: the source stream goes straight into the volume filter.
        0 => parts.push(format!("[{input}:a]anull[{last}]")),
        _ => {
            for (i, (a, b)) in segments.iter().enumerate() {
                parts.push(format!(
                    "[{input}:a]atrim=start={}:end={},asetpts=N/SR/TB[a{i}]",
                    secs(*a),
                    secs(*b)
                ));
            }
            if segments.len() == 1 {
                // One segment needs no concat — rename its pad instead of
                // building a one-input concat filter that does nothing.
                parts[0] = parts[0].replace("[a0]", &format!("[{last}]"));
            } else {
                let inputs: String = (0..segments.len()).map(|i| format!("[a{i}]")).collect();
                parts.push(format!(
                    "{inputs}concat=n={}:v=0:a=1[{last}]",
                    segments.len()
                ));
            }
        }
    }
    if gain_db != 0.0 {
        parts.push(format!("[{last}]volume={gain_db:.2}dB[aout]"));
    }
    Some(parts.join(";"))
}

fn push(a: &mut Vec<String>, parts: &[&str]) {
    a.extend(parts.iter().map(|s| s.to_string()));
}

/// The ffmpeg argument list for an **exact** save: RGBA rawvideo on stdin at
/// the source frame rate for the picture (already graded and cropped by the
/// frame walk), the source file as a second input for the sound.
pub fn exact_args(plan: &Plan, dest: &Path) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    push(
        &mut a,
        &["-y", "-v", "error", "-nostats", "-progress", "pipe:1"],
    );

    let audio_input = if plan.has_video {
        let (w, h) = plan.output_size();
        push(&mut a, &["-f", "rawvideo", "-pix_fmt", "rgba"]);
        a.push("-s".into());
        a.push(format!("{w}x{h}"));
        a.push("-framerate".into());
        a.push(format!("{}/{}", plan.fps.0.max(1), plan.fps.1.max(1)));
        push(&mut a, &["-i", "pipe:0"]);
        1
    } else {
        0
    };

    if plan.has_audio {
        a.push("-i".into());
        a.push(plan.src.to_string_lossy().into_owned());
    }

    let filter = if plan.has_audio {
        // An untrimmed save passes no segments at all, so a gain-only chain is
        // a `volume` and nothing else.
        let segments: &[Range] = if plan.is_whole() { &[] } else { &plan.segments };
        audio_filter(segments, audio_input, plan.gain_db)
    } else {
        None
    };
    if let Some(f) = &filter {
        a.push("-filter_complex".into());
        a.push(f.clone());
    }

    if plan.has_video {
        push(&mut a, &["-map", "0:v"]);
    }
    if plan.has_audio {
        a.push("-map".into());
        a.push(match &filter {
            Some(_) => "[aout]".into(),
            None => format!("{audio_input}:a"),
        });
    }

    a.extend(plan.container.video_codec_args(plan.video_crf));
    if plan.has_audio {
        a.extend(plan.container.audio_codec_args(plan.audio_q));
    }
    if plan.container == Container::Mp4
        || matches!(plan.container, Container::Audio(AudioOnly::M4a))
    {
        push(&mut a, &["-movflags", "+faststart"]);
    }
    push(&mut a, &["-f", plan.container.muxer()]);
    a.push(dest.to_string_lossy().into_owned());
    a
}

/// The ffmpeg argument list for **one** stream-copied segment: `-ss` before
/// `-i` so the demuxer seeks rather than the decoder, and `-c copy` so nothing
/// is re-encoded at all. The range must already be keyframe-snapped.
///
/// `audio` is false for a muted save, and `-an` keeps it a copy: dropping a
/// stream is not encoding one, so the mute toggle is available on the fast
/// path exactly as it is on the slow one.
pub fn copy_args(src: &Path, range: Range, dest: &Path, muxer: &str, audio: bool) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    push(
        &mut a,
        &["-y", "-v", "error", "-nostats", "-progress", "pipe:1"],
    );
    a.push("-ss".into());
    a.push(secs(range.0));
    a.push("-to".into());
    a.push(secs(range.1));
    a.push("-i".into());
    a.push(src.to_string_lossy().into_owned());
    push(&mut a, &["-c", "copy", "-avoid_negative_ts", "make_zero"]);
    if !audio {
        a.push("-an".into());
    }
    push(&mut a, &["-f", muxer]);
    a.push(dest.to_string_lossy().into_owned());
    a
}

/// The concat-demuxer pass that joins the stream-copied pieces, still without
/// re-encoding. `list` is the `.txt` written beside them.
pub fn concat_args(list: &Path, dest: &Path, muxer: &str) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    push(
        &mut a,
        &["-y", "-v", "error", "-nostats", "-progress", "pipe:1"],
    );
    push(&mut a, &["-f", "concat", "-safe", "0", "-i"]);
    a.push(list.to_string_lossy().into_owned());
    push(&mut a, &["-c", "copy"]);
    push(&mut a, &["-f", muxer]);
    a.push(dest.to_string_lossy().into_owned());
    a
}

// ── Running one ────────────────────────────────────────────────────────────

/// What a save reports back as it goes, and how it is told to stop.
///
/// The argument is 0..=1; the **return** is "keep going". A clip export is
/// minutes of work, so it needs a way out — and the one thing it already does
/// at a fine grain is report progress, so that is where the question is asked.
/// Returning `false` unwinds with [`CANCELLED`]: the ffmpeg child is killed,
/// the scratch files go with it (`Scratch`'s `Drop`), and the destination is
/// never renamed into place.
pub type Progress<'a> = &'a mut dyn FnMut(f32) -> bool;

/// The error a cancelled export unwinds with. A sentinel rather than a variant
/// because every failure on this path is already a `String` from ffmpeg;
/// [`is_cancelled`] is the only thing that ever looks at it.
pub const CANCELLED: &str = "\0cancelled";

pub fn is_cancelled(e: &str) -> bool {
    e == CANCELLED
}

#[derive(Debug)]
pub struct Outcome {
    /// The largest distance any cut edge had to move to reach a keyframe, for
    /// the stream-copy toast. `None` for an exact save, `Some(0)` when a
    /// stream copy happened to land on keyframes already.
    pub snap_us: Option<i64>,
}

/// Files a job creates besides its output; removed on every exit path.
struct Scratch {
    dir: PathBuf,
    part: PathBuf,
    pieces: Vec<PathBuf>,
    list: Option<PathBuf>,
}

impl Scratch {
    fn new(dest: &Path) -> Scratch {
        let mut part = dest.as_os_str().to_os_string();
        part.push(".part");
        Scratch {
            dir: dest.parent().unwrap_or(Path::new(".")).to_path_buf(),
            part: PathBuf::from(part),
            pieces: Vec::new(),
            list: None,
        }
    }

    fn piece(&mut self, n: usize, ext: &str) -> PathBuf {
        let p = self
            .dir
            .join(format!(".dlv-copy-{}-{n}.{ext}", std::process::id()));
        self.pieces.push(p.clone());
        p
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.part);
        for p in &self.pieces {
            let _ = std::fs::remove_file(p);
        }
        if let Some(l) = &self.list {
            let _ = std::fs::remove_file(l);
        }
    }
}

/// **One** frame out of a clip, as RGBA at the source's own size (`Alt`+`s`).
///
/// Deliberately *ungraded and uncropped*: the caller hands the pixels to the
/// same still bake a photograph goes through, and that bake applies the whole
/// document — crop, grade, annotations — in source coordinates. Applying the
/// crop here as well would move every annotation, and applying the grade twice
/// would be visible.
///
/// The decode is a seek to the keyframe at or before `at_us` and a walk
/// forward, because a seek does not land on a frame: it lands on the last
/// keyframe you can decode from. Whichever frame the walk is holding when it
/// reaches the target is the frame that was on screen.
pub fn grab_frame(
    src: &Path,
    at_us: i64,
    device: &egui_wgpu::wgpu::Device,
    queue: &egui_wgpu::wgpu::Queue,
) -> Result<(u32, u32, Vec<u8>), String> {
    let mut dec =
        dv_media::VideoDecoder::open(src).map_err(|e| format!("opening {}: {e}", src.display()))?;
    dec.seek(at_us.max(0))
        .map_err(|e| format!("seeking to {at_us} µs: {e}"))?;
    let mut held: Option<dv_media::Nv12Frame> = None;
    loop {
        match dec.next_frame() {
            Ok(Some(frame)) => {
                let reached = frame.pts_us >= at_us;
                held = Some(frame);
                if reached {
                    break;
                }
            }
            // Past the end: the last frame decoded is the one showing.
            Ok(None) => break,
            Err(e) => return Err(format!("decoding: {e}")),
        }
    }
    let frame = held.ok_or("no frame at that point in the clip")?;
    let (w, h) = (frame.width, frame.height);
    let mut renderer = render::FrameRenderer::new(device, queue, w, h)?;
    let rgba = renderer.render(&frame, [0.0, 0.0, 1.0, 1.0], &GradeParams::default())?;
    Ok((w, h, rgba.to_vec()))
}

/// Run one save to completion. Blocking — the export worker calls it.
///
/// `device`/`queue` are the app's own, cloned; they are only touched on the
/// exact video path.
pub fn run(
    plan: &Plan,
    device: Option<&egui_wgpu::wgpu::Device>,
    queue: Option<&egui_wgpu::wgpu::Queue>,
    progress: Progress,
) -> Result<Outcome, String> {
    if plan.segments.is_empty() {
        return Err("nothing to save: every frame has been cut".into());
    }
    let mut scratch = Scratch::new(&plan.dest);
    let outcome = match plan.mode {
        Mode::StreamCopy => run_stream_copy(plan, &mut scratch, progress)?,
        Mode::Exact => {
            run_exact(plan, &mut scratch, device, queue, progress)?;
            Outcome { snap_us: None }
        }
    };
    // Rename last: an interrupted save never replaces a good file with half
    // of one (M4's rule, kept).
    std::fs::rename(&scratch.part, &plan.dest).map_err(|e| format!("renaming into place: {e}"))?;
    Ok(outcome)
}

fn run_exact(
    plan: &Plan,
    scratch: &mut Scratch,
    device: Option<&egui_wgpu::wgpu::Device>,
    queue: Option<&egui_wgpu::wgpu::Queue>,
    progress: Progress,
) -> Result<(), String> {
    let args = exact_args(plan, &scratch.part);
    log::info!("export: ffmpeg {}", args.join(" "));
    let mut child = spawn(&args, plan.has_video)?;

    if !plan.has_video {
        // Audio only: ffmpeg does all of it, and `-progress` is the only
        // clock there is.
        return wait_with_progress(child, plan.kept_us(), progress);
    }

    let (Some(device), Some(queue)) = (device, queue) else {
        return Err("no GPU device for the frame walk".into());
    };
    // The *shader's* size, which is the output's before the turn: what ffmpeg
    // was told to expect is `output_size`, and the walk rotates each frame into
    // it (§6 M15).
    let (w, h) = plan.render_size();
    let mut renderer = render::FrameRenderer::new(device, queue, w, h)?;

    let mut stdin = child.get().stdin.take().ok_or("ffmpeg stdin")?;
    // ffmpeg's stdout must be drained or the pipe fills and the encode
    // deadlocks behind our frame writes.
    let stdout = child.get().stdout.take();
    let drain = std::thread::spawn(move || {
        if let Some(out) = stdout {
            for _ in BufReader::new(out).lines() {}
        }
    });

    let walk = walk(plan, &mut renderer, &mut stdin, progress);
    drop(stdin); // EOF → ffmpeg finalizes
    let status = child
        .get()
        .wait()
        .map_err(|e| format!("waiting for ffmpeg: {e}"))?;
    let _ = drain.join();
    walk?;
    if !status.success() {
        return Err(format!("ffmpeg exited {status}"));
    }
    Ok(())
}

/// Decode every kept segment, render each frame through the preview's own
/// shader with the grade and crop applied, and pipe the RGBA out.
fn walk(
    plan: &Plan,
    renderer: &mut render::FrameRenderer,
    stdin: &mut impl Write,
    progress: Progress,
) -> Result<(), String> {
    let mut dec = dv_media::VideoDecoder::open(&plan.src)
        .map_err(|e| format!("opening {}: {e}", plan.src.display()))?;
    let window = plan.window();
    let (ox, oy, _, _) = plan.crop_pixels();
    let (w, h) = plan.output_size();
    let (rw, rh) = plan.render_size();
    let expected = plan.expected_frames().max(1);
    let mut written = 0u64;
    let mut last_reported = -1.0f32;

    for &(a, b) in &plan.segments {
        // A seek lands on the keyframe at or before the target, so the frames
        // between it and the in point are decoded and thrown away — that is
        // what "exact cut" costs, and it is the whole difference from `C`.
        dec.seek(a).map_err(|e| format!("seeking to {a} µs: {e}"))?;
        loop {
            let frame = match dec.next_frame() {
                Ok(Some(f)) => f,
                Ok(None) => break,
                Err(e) => return Err(format!("decoding: {e}")),
            };
            if frame.pts_us < a {
                continue;
            }
            if frame.pts_us >= b {
                break;
            }
            let rgba = renderer.render(&frame, window, &plan.grade)?;
            // **The turn, between the shader and the annotations** (§6 M15) —
            // the same place the still bake puts it, and the reason it cannot be
            // an ffmpeg filter: everything drawn from here on is in the grid that
            // was on screen, which is the turned one. `save::orient` is the
            // still path's own pass, so a rotated clip and a rotated photograph
            // are the same permutation.
            let turned;
            let rgba: &[u8] = match plan.orient {
                dlv_doc::Orientation::Normal => rgba,
                orient => {
                    turned = dlv_doc::save::orient(rw, rh, rgba, orient).2;
                    &turned
                }
            };
            // The annotations go on last, on the CPU, through the still bake's
            // own rasterizer — the same tiny-skia path a screenshot and a gif
            // take, so an arrow on a clip is the same arrow. The shader has
            // already cropped, so they are drawn into the crop's own frame
            // (`annotate_region`) — in *display* pixels, which is what the
            // offset off `crop_pixels` is now measured in.
            let ops = plan.annots_at(frame.pts_us);
            let annotated;
            let rgba: &[u8] = if ops.is_empty() {
                rgba
            } else {
                annotated = dlv_doc::save::annotate_region(w, h, rgba.to_vec(), ox, oy, &ops)
                    .map_err(|e| format!("drawing the annotations: {e}"))?;
                &annotated
            };
            stdin
                .write_all(rgba)
                .map_err(|e| format!("piping a frame to ffmpeg: {e}"))?;
            written += 1;
            let p = (written as f32 / expected as f32).clamp(0.0, 1.0);
            if p - last_reported >= 0.01 {
                last_reported = p;
            }
            // The **cancel** is asked on every frame, not only on the ones that
            // move the bar. `expected` is an estimate — a VFR source, or the
            // `(25, 1)` fallback for a file whose rate could not be read, runs
            // the walk past it — and once `p` clamps at 1.0 the delta never
            // opens again, so a bar-gated question stops being asked for the
            // whole tail of the encode and `Cancel` there did nothing. The
            // number handed over is still the last one that moved, so nothing
            // about what the bar shows changes.
            if !progress(last_reported) {
                return Err(CANCELLED.into());
            }
        }
    }
    stdin.flush().ok();
    if written == 0 {
        return Err("nothing to save: no frames in the kept range".into());
    }
    log::info!("export: wrote {written} frames (expected ~{expected})");
    Ok(())
}

fn run_stream_copy(
    plan: &Plan,
    scratch: &mut Scratch,
    progress: Progress,
) -> Result<Outcome, String> {
    let index = dv_media::KeyframeIndex::build(&plan.src)
        .map_err(|e| format!("building the keyframe index: {e}"))?;
    let keyframes = trim::keyframe_times(&index);
    let snapped = trim::snap_segments(&keyframes, &plan.segments, plan.duration_us);
    if snapped.is_empty() {
        return Err("nothing to copy: the range snapped away to nothing".into());
    }
    let snap_us = snapped.iter().map(|s| s.max_shift_us()).max().unwrap_or(0);
    let muxer = plan.container.muxer();
    let ext = plan.container.ext();

    if snapped.len() == 1 {
        let args = copy_args(
            &plan.src,
            snapped[0].range,
            &scratch.part,
            muxer,
            plan.has_audio,
        );
        log::info!("export: ffmpeg {}", args.join(" "));
        let child = spawn(&args, false)?;
        wait_with_progress(child, plan.kept_us(), progress)?;
        return Ok(Outcome {
            snap_us: Some(snap_us),
        });
    }

    // Several kept ranges: copy each, then join them with the concat demuxer
    // — still without re-encoding a single frame.
    let mut lines = String::new();
    for (n, s) in snapped.iter().enumerate() {
        let piece = scratch.piece(n, ext);
        let args = copy_args(&plan.src, s.range, &piece, muxer, plan.has_audio);
        let child = spawn(&args, false)?;
        wait_with_progress(child, (s.range.1 - s.range.0).max(1), &mut |p| {
            progress((n as f32 + p) / snapped.len() as f32)
        })?;
        // The concat demuxer's own quoting: a literal path in single quotes,
        // with any embedded quote escaped.
        lines.push_str(&format!(
            "file '{}'\n",
            piece.to_string_lossy().replace('\'', "'\\''")
        ));
    }
    let list = scratch
        .dir
        .join(format!(".dlv-copy-{}.txt", std::process::id()));
    std::fs::write(&list, lines).map_err(|e| format!("writing the concat list: {e}"))?;
    scratch.list = Some(list.clone());
    let args = concat_args(&list, &scratch.part, muxer);
    log::info!("export: ffmpeg {}", args.join(" "));
    let child = spawn(&args, false)?;
    wait_with_progress(child, plan.kept_us(), progress)?;
    Ok(Outcome {
        snap_us: Some(snap_us),
    })
}

/// A spawned ffmpeg, reaped on **every** way out of the function that started
/// it. `Child` does not wait on drop — it only closes the pipes — so an early
/// return between the spawn and the `wait` leaves the encoder running, and then
/// a zombie for as long as the app lives. The exact path has several such
/// returns (no GPU device, a renderer that will not build, a missing stdin, a
/// failed `wait`), which is why this is a guard rather than a `kill()` written
/// out at each of them.
struct Reaped(Option<Child>);

impl Reaped {
    /// The child, for the pipes and the one real `wait`.
    fn get(&mut self) -> &mut Child {
        self.0.as_mut().expect("the child is only taken on drop")
    }
}

impl Drop for Reaped {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            // Both, in this order, and both ignored: `kill` fails harmlessly on
            // a child that has already exited (and refuses to signal a recycled
            // pid), and `wait` on one already waited for hands back the status
            // it cached. What matters is that a child which is *still running*
            // is stopped and then reaped.
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn spawn(args: &[String], pipe_stdin: bool) -> Result<Reaped, String> {
    let mut cmd = Command::new("ffmpeg");
    if !pipe_stdin {
        cmd.arg("-nostdin");
    }
    cmd.args(args)
        .stdin(if pipe_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.spawn()
        .map(|c| Reaped(Some(c)))
        .map_err(|e| format!("spawning ffmpeg (is it on PATH?): {e}"))
}

/// Drive a child that does all its own work, turning `-progress`'s
/// `out_time_us` into a fraction of `total_us`.
fn wait_with_progress(mut child: Reaped, total_us: i64, progress: Progress) -> Result<(), String> {
    let stderr = child.get().stderr.take();
    let tail = std::thread::spawn(move || {
        let mut lines: Vec<String> = Vec::new();
        if let Some(err) = stderr {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                lines.push(line);
                if lines.len() > 12 {
                    lines.remove(0);
                }
            }
        }
        lines.join("\n")
    });
    let mut cancelled = false;
    if let Some(out) = child.get().stdout.take() {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if let Some(us) = line
                .strip_prefix("out_time_us=")
                .and_then(|v| v.trim().parse::<i64>().ok())
            {
                if !progress((us as f32 / total_us.max(1) as f32).clamp(0.0, 1.0)) {
                    // Stop the encoder rather than merely stop watching it: an
                    // abandoned ffmpeg would go on writing the `.part` file
                    // that `Scratch` is about to delete out from under it.
                    let _ = child.get().kill();
                    cancelled = true;
                    break;
                }
            }
        }
    }
    let status = child
        .get()
        .wait()
        .map_err(|e| format!("waiting for ffmpeg: {e}"))?;
    let tail = tail.join().unwrap_or_default();
    if cancelled {
        return Err(CANCELLED.into());
    }
    if !status.success() {
        return Err(if tail.is_empty() {
            format!("ffmpeg exited {status}")
        } else {
            format!("ffmpeg: {tail}")
        });
    }
    Ok(())
}

/// A snap distance as the toast says it: milliseconds under a second,
/// otherwise seconds to one decimal.
pub fn snap_label(us: i64) -> String {
    if us < 1_000_000 {
        format!("{} ms", (us as f64 / 1000.0).round() as i64)
    } else {
        format!("{:.1} s", us as f64 / 1e6)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> Plan {
        Plan {
            src: PathBuf::from("/f/clip.mp4"),
            dest: PathBuf::from("/f/clip-v1.mp4"),
            segments: vec![(500_000, 2_500_000)],
            duration_us: 3_000_000,
            crop: None,
            orient: dlv_doc::Orientation::Normal,
            grade: GradeParams::default(),
            annots: Vec::new(),
            source_size: (320, 240),
            fps: (25, 1),
            has_video: true,
            has_audio: true,
            gain_db: 0.0,
            container: Container::Mp4,
            video_crf: Container::Mp4.default_crf(),
            audio_q: 0,
            mode: Mode::Exact,
        }
    }

    fn joined(a: &[String]) -> String {
        a.join(" ")
    }

    #[test]
    fn seconds_never_go_scientific() {
        assert_eq!(secs(0), "0.000000");
        assert_eq!(secs(1), "0.000001");
        assert_eq!(secs(2_500_000), "2.500000");
        assert_eq!(secs(-5), "0.000000");
    }

    #[test]
    fn one_kept_range_needs_no_concat() {
        let f = audio_filter(&[(500_000, 2_500_000)], 1, 0.0).expect("filter");
        assert_eq!(
            f,
            "[1:a]atrim=start=0.500000:end=2.500000,asetpts=N/SR/TB[aout]"
        );
        assert!(!f.contains("concat"));
    }

    #[test]
    fn several_kept_ranges_concat_in_order() {
        let f = audio_filter(&[(0, 1_000_000), (2_000_000, 3_000_000)], 1, 0.0).expect("filter");
        assert!(f.contains("[1:a]atrim=start=0.000000:end=1.000000,asetpts=N/SR/TB[a0]"));
        assert!(f.contains("[1:a]atrim=start=2.000000:end=3.000000,asetpts=N/SR/TB[a1]"));
        assert!(f.ends_with("[a0][a1]concat=n=2:v=0:a=1[aout]"));
    }

    #[test]
    fn no_segments_means_no_filter() {
        assert!(audio_filter(&[], 1, 0.0).is_none());
    }

    /// A gain with no trim is a chain of its own — there is no `-af` to put it
    /// on once `-filter_complex` is in the argument list.
    #[test]
    fn a_gain_alone_still_builds_a_chain() {
        let f = audio_filter(&[], 1, 6.0).expect("filter");
        assert_eq!(f, "[1:a]anull[acut];[acut]volume=6.00dB[aout]");
        // …and with a trim it rides on the end of the trim's own chain.
        let f = audio_filter(&[(0, 1_000_000)], 1, -3.5).expect("filter");
        assert!(f.ends_with("[acut];[acut]volume=-3.50dB[aout]"));
        assert!(f.starts_with("[1:a]atrim=start=0.000000:end=1.000000"));
    }

    /// The whole point of the field: an untrimmed clip whose gain was nudged
    /// still gets its audio rewritten, where before it was mapped straight
    /// across and the edit was silently dropped.
    #[test]
    fn an_untrimmed_save_with_a_gain_filters_the_audio() {
        let mut p = plan();
        p.segments = vec![(0, 3_000_000)];
        p.gain_db = 4.0;
        let s = joined(&exact_args(&p, Path::new("/f/out.part")));
        assert!(s.contains("-filter_complex [1:a]anull[acut];[acut]volume=4.00dB[aout]"));
        assert!(s.contains("-map [aout]"));
    }

    #[test]
    fn the_exact_args_pipe_rawvideo_and_take_audio_from_the_source() {
        let s = joined(&exact_args(&plan(), Path::new("/f/clip-v1.mp4.part")));
        assert!(s.contains("-f rawvideo -pix_fmt rgba -s 320x240 -framerate 25/1 -i pipe:0"));
        assert!(s.contains("-i /f/clip.mp4"));
        assert!(s.contains("-filter_complex [1:a]atrim=start=0.500000:end=2.500000"));
        assert!(s.contains("-map 0:v -map [aout]"));
        assert!(s.contains("-c:v libx264 -crf 18 -preset medium -pix_fmt yuv420p"));
        assert!(s.contains("-c:a aac -b:a 192k"));
        assert!(s.contains("-movflags +faststart -f mp4"));
        assert!(s.ends_with("/f/clip-v1.mp4.part"));
        assert!(s.contains("-progress pipe:1"));
    }

    /// An untrimmed save has nothing to filter — the audio is mapped straight
    /// across rather than being run through a no-op `atrim`.
    #[test]
    fn an_untrimmed_save_maps_the_audio_directly() {
        let mut p = plan();
        p.segments = vec![(0, 3_000_000)];
        let s = joined(&exact_args(&p, Path::new("/f/out.part")));
        assert!(!s.contains("-filter_complex"));
        assert!(s.contains("-map 0:v -map 1:a"));
    }

    #[test]
    fn a_silent_source_gets_no_audio_stream() {
        let mut p = plan();
        p.has_audio = false;
        let s = joined(&exact_args(&p, Path::new("/f/out.part")));
        assert!(!s.contains("-c:a"));
        assert!(!s.contains("-map 1:a"));
        assert!(!s.contains("/f/clip.mp4")); // the source is not even an input
        assert!(s.contains("-map 0:v"));
    }

    #[test]
    fn webm_stays_webm_all_the_way_down() {
        let mut p = plan();
        p.container = Container::Webm;
        p.video_crf = Container::Webm.default_crf();
        let s = joined(&exact_args(&p, Path::new("/f/out.part")));
        assert!(s.contains("-c:v libvpx-vp9 -crf 31 -b:v 0"));
        assert!(s.contains("-c:a libopus -b:a 128k"));
        assert!(s.contains("-f webm"));
        assert!(!s.contains("faststart")); // an mp4-only flag
        assert_eq!(Container::same_as(Path::new("/f/a.webm")), Container::Webm);
        assert_eq!(Container::same_as(Path::new("/f/a.mkv")), Container::Mp4);
    }

    #[test]
    fn an_audio_document_has_one_input_and_no_video() {
        let mut p = plan();
        p.has_video = false;
        p.container = Container::Audio(AudioOnly::Mp3);
        p.audio_q = p.container.default_audio_quality();
        p.dest = PathBuf::from("/f/tone-v1.mp3");
        let s = joined(&exact_args(&p, Path::new("/f/tone-v1.mp3.part")));
        assert!(!s.contains("rawvideo"));
        // The source is input 0 now, so the filter reads [0:a].
        assert!(s.contains("-filter_complex [0:a]atrim="));
        assert!(s.contains("-map [aout]"));
        assert!(!s.contains("-map 0:v"));
        assert!(s.contains("-c:a libmp3lame -q:a 2"));
        assert!(s.contains("-f mp3"));
    }

    /// Every lossy audio codec's dial reaches both of its own ends, and a
    /// number from another codec's dial is clamped rather than passed through.
    #[test]
    fn the_audio_quality_is_the_codecs_own() {
        let mut p = plan();
        p.has_video = false;
        for (codec, worst, best) in [
            (AudioOnly::M4a, "-b:a 64k", "-b:a 255k"),
            (AudioOnly::Mp3, "-q:a 6", "-q:a 0"),
            (AudioOnly::Opus, "-b:a 48k", "-b:a 192k"),
        ] {
            p.container = Container::Audio(codec);
            let (w, b, _) = codec.quality_range().expect("a dial");
            p.audio_q = w;
            let s = joined(&exact_args(&p, Path::new("/f/out.part")));
            assert!(s.contains(worst), "{codec:?} worst: {s}");
            p.audio_q = b;
            let s = joined(&exact_args(&p, Path::new("/f/out.part")));
            assert!(s.contains(best), "{codec:?} best: {s}");
        }
        // Out of range is clamped, not passed on.
        p.container = Container::Audio(AudioOnly::Opus);
        p.audio_q = 240;
        let s = joined(&exact_args(&p, Path::new("/f/out.part")));
        assert!(s.contains("-b:a 192k"), "clamped to Opus's best: {s}");
        // The lossless pair ignore it entirely.
        for codec in [AudioOnly::Flac, AudioOnly::Wav] {
            assert_eq!(codec.quality_range(), None);
            p.container = Container::Audio(codec);
            p.audio_q = 200;
            let s = joined(&exact_args(&p, Path::new("/f/out.part")));
            assert!(!s.contains("-b:a") && !s.contains("-q:a"), "{codec:?}: {s}");
        }
    }

    #[test]
    fn audio_outputs_keep_the_source_kind() {
        for (name, want) in [
            ("a.mp3", AudioOnly::Mp3),
            ("a.MP3", AudioOnly::Mp3),
            ("a.wav", AudioOnly::Wav),
            ("a.flac", AudioOnly::Flac),
            ("a.opus", AudioOnly::Opus),
            ("a.ogg", AudioOnly::Opus),
            ("a.m4a", AudioOnly::M4a),
            ("a.aac", AudioOnly::M4a),
        ] {
            assert_eq!(AudioOnly::same_as(Path::new(name)), want, "{name}");
        }
    }

    /// The quality slider reaches both ends of the scale it is drawn for, and
    /// a number from the *other* codec's scale is clamped rather than passed
    /// through — 18 is "very good" in H.264 and off the end of VP9's range.
    #[test]
    fn the_crf_is_the_containers_own_and_is_clamped_to_its_scale() {
        let mut p = plan();
        for crf in [14u8, 32] {
            p.video_crf = crf;
            let s = joined(&exact_args(&p, Path::new("/f/out.part")));
            assert!(s.contains(&format!("-crf {crf}")), "x264 crf {crf}");
        }
        p.container = Container::Webm;
        p.video_crf = 18; // H.264's default, on VP9's scale
        let s = joined(&exact_args(&p, Path::new("/f/out.part")));
        assert!(s.contains("-crf 20"), "clamped to VP9's best: {s}");
        p.video_crf = 99;
        let s = joined(&exact_args(&p, Path::new("/f/out.part")));
        assert!(s.contains("-crf 45"), "clamped to VP9's worst: {s}");
        // An audio-only save has no video codec to give a crf to.
        assert_eq!(Container::Audio(AudioOnly::Mp3).crf_range(), None);
        assert_eq!(Container::Audio(AudioOnly::Mp3).default_crf(), 0);
    }

    #[test]
    fn a_stream_copy_seeks_before_the_input_and_copies() {
        let s = joined(&copy_args(
            Path::new("/f/clip.mp4"),
            (1_000_000, 2_000_000),
            Path::new("/f/out.part"),
            "mp4",
            true,
        ));
        // `-ss` must precede `-i`, or ffmpeg decodes up to the point instead.
        let ss = s.find("-ss").expect("-ss");
        let i = s.find("-i /f/clip.mp4").expect("-i");
        assert!(ss < i);
        assert!(s.contains("-ss 1.000000 -to 2.000000"));
        assert!(s.contains("-c copy -avoid_negative_ts make_zero"));
        assert!(s.contains("-f mp4"));
        assert!(!s.contains("-an"), "an unmuted copy keeps the sound");
    }

    /// A muted copy is still a copy: `-an` drops the stream rather than
    /// re-encoding what is left.
    #[test]
    fn a_muted_stream_copy_drops_the_audio_without_re_encoding() {
        let s = joined(&copy_args(
            Path::new("/f/clip.mp4"),
            (0, 1_000_000),
            Path::new("/f/out.part"),
            "mp4",
            false,
        ));
        assert!(s.contains("-c copy"));
        assert!(s.contains("-an"));
        assert!(!s.contains("-c:a"));
    }

    #[test]
    fn the_concat_pass_re_encodes_nothing() {
        let s = joined(&concat_args(
            Path::new("/f/list.txt"),
            Path::new("/f/out.part"),
            "mp4",
        ));
        assert!(s.contains("-f concat -safe 0 -i /f/list.txt"));
        assert!(s.contains("-c copy"));
    }

    #[test]
    fn the_crop_becomes_an_even_output_and_a_uv_window() {
        let mut p = plan();
        // An odd-sized crop off the middle of a 320×240 frame.
        p.crop = Some(Rect {
            x0: 80.0,
            y0: 60.0,
            x1: 241.0,
            y1: 181.0,
        });
        assert_eq!(p.crop_pixels(), (80, 60, 161, 121));
        // Rounded *down* to even: yuv420p has no odd dimensions.
        assert_eq!(p.output_size(), (160, 120));
        let w = p.window();
        assert!((w[0] - 0.25).abs() < 1e-6);
        assert!((w[1] - 0.25).abs() < 1e-6);
        assert!((w[2] - 0.5).abs() < 1e-6);
        assert!((w[3] - 0.5).abs() < 1e-6);
    }

    /// §6 M15: the crop is in the grid on screen, so on a turned clip the shader
    /// still has to be handed a *source* window — and the size ffmpeg is told to
    /// expect is the turned one.
    #[test]
    fn a_rotated_clip_crops_in_display_space_and_renders_in_source_space() {
        let mut p = plan();
        p.orient = dlv_doc::Orientation::Rotate90;
        // 320×240 on its side is 240×320.
        assert_eq!(p.display_size(), (240, 320));
        assert_eq!(p.output_size(), (240, 320));
        // The shader still draws a landscape frame; the walk turns it.
        assert_eq!(p.render_size(), (320, 240));
        assert_eq!(p.window(), [0.0, 0.0, 1.0, 1.0]);
        // What ffmpeg is told to expect is what is piped: the turned size.
        let s = joined(&exact_args(&p, Path::new("/f/out.part")));
        assert!(s.contains("-s 240x320"), "{s}");

        // A crop of the top-left quarter of the *turned* picture: a quarter turn
        // clockwise puts the source's left edge along the top, so the pixels
        // behind that corner are the source's **bottom-left** quarter — and that
        // is the window the shader has to be given.
        p.crop = Some(Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 120.0,
            y1: 160.0,
        });
        assert_eq!(p.crop_pixels(), (0, 0, 120, 160));
        assert_eq!(p.output_size(), (120, 160));
        assert_eq!(p.render_size(), (160, 120));
        let w = p.window();
        assert!((w[0] - 0.0).abs() < 1e-6, "{w:?}");
        assert!((w[1] - 0.5).abs() < 1e-6, "{w:?}");
        assert!((w[2] - 0.5).abs() < 1e-6, "{w:?}");
        assert!((w[3] - 0.5).abs() < 1e-6, "{w:?}");

        // A flip does not swap the axes, and its window is the mirrored half.
        let mut f = plan();
        f.orient = dlv_doc::Orientation::FlipH;
        f.crop = Some(Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 160.0,
            y1: 240.0,
        });
        assert_eq!(f.output_size(), (160, 240));
        assert_eq!(f.render_size(), (160, 240));
        let w = f.window();
        assert!((w[0] - 0.5).abs() < 1e-6, "{w:?}");
        assert!((w[2] - 0.5).abs() < 1e-6, "{w:?}");
    }

    #[test]
    fn no_crop_is_the_whole_frame_and_the_identity_window() {
        let p = plan();
        assert_eq!(p.output_size(), (320, 240));
        assert_eq!(p.window(), [0.0, 0.0, 1.0, 1.0]);
    }

    /// The walk asks one question per frame, and this is it: which marks does
    /// this frame's own pts fall inside?
    #[test]
    fn the_walk_draws_only_the_annotations_that_cover_the_frame() {
        use dlv_doc::edit::{Annot, AnnotOp, Point, Span, Style};

        let arrow = |x: f32| AnnotOp::Arrow {
            from: Point::new(x, 0.0),
            to: Point::new(x + 40.0, 40.0),
            style: Style::default(),
        };
        let mut p = plan();
        p.annots = vec![
            Annot::timed(
                arrow(0.0),
                Span {
                    start_us: 0,
                    end_us: 1_000_000,
                },
            ),
            Annot::timed(
                arrow(100.0),
                Span {
                    start_us: 900_000,
                    end_us: 2_500_000,
                },
            ),
        ];
        assert_eq!(p.annots_at(0).len(), 1);
        assert_eq!(p.annots_at(950_000).len(), 2);
        // Half-open at the end: the frame a window stops on is already past it.
        assert_eq!(p.annots_at(1_000_000).len(), 1);
        assert_eq!(p.annots_at(2_400_000).len(), 1);
        assert!(p.annots_at(2_500_000).is_empty());
        assert!(p.annots_at(9_000_000).is_empty());
    }

    /// **The trim/cut interaction.** A window is in source time and the walk
    /// reads each decoded frame's own source pts, so a mark shows over exactly
    /// the source moments it covers — however the clip is cut down around it. A
    /// mark that lives entirely inside a removed range simply never appears.
    #[test]
    fn a_window_survives_a_trim_and_falls_into_a_cut() {
        use dlv_doc::edit::{Annot, AnnotOp, Rect as ARect, Span, Style};

        let mark = |a, b| {
            Annot::timed(
                AnnotOp::Rect {
                    rect: ARect::from_size(20.0, 20.0),
                    style: Style::default(),
                    angle: 0.0,
                },
                Span {
                    start_us: a,
                    end_us: b,
                },
            )
        };
        let mut p = plan();
        // Trimmed to 0.5–2.5 s with 1.2–1.6 s cut out of the middle.
        p.segments = trim::kept_segments(
            3_000_000,
            Some((500_000, 2_500_000)),
            &[(1_200_000, 1_600_000)],
        );
        assert_eq!(
            p.segments,
            vec![(500_000, 1_200_000), (1_600_000, 2_500_000)]
        );
        p.annots = vec![
            mark(0, 400_000),           // before the in point
            mark(600_000, 1_100_000),   // inside the first kept span
            mark(1_250_000, 1_500_000), // wholly inside the cut
            mark(1_500_000, 1_800_000), // straddling the cut's far edge
            mark(2_600_000, 2_900_000), // after the out point
        ];

        // What the walk would draw, frame by frame, over the frames it keeps.
        let drawn = |t: i64| p.annots_at(t).len();
        assert_eq!(drawn(700_000), 1);
        assert_eq!(drawn(1_050_000), 1);
        assert_eq!(drawn(1_150_000), 0); // its window ran out before the cut did
        assert_eq!(drawn(1_700_000), 1); // the straddling one, on its kept half
        assert_eq!(drawn(2_000_000), 0);
        // The three that no kept frame can reach never get drawn at all: no
        // frame at 0.2 s, 1.3 s or 2.7 s is written.
        for (a, b) in &p.segments {
            for t in [0, 200_000, 1_300_000, 2_700_000] {
                assert!(t < *a || t >= *b, "{t} should not be in a kept segment");
            }
        }
        // …and the mark inside the cut is only ever visible where nothing is
        // written, which is the same statement said from its own side.
        assert_eq!(drawn(1_300_000), 1);
    }

    #[test]
    fn the_frame_estimate_follows_the_kept_length() {
        let p = plan();
        assert_eq!(p.kept_us(), 2_000_000);
        assert_eq!(p.expected_frames(), 50); // 2 s at 25 fps
    }

    #[test]
    fn snap_distances_read_like_durations() {
        assert_eq!(snap_label(0), "0 ms");
        assert_eq!(snap_label(400_000), "400 ms");
        assert_eq!(snap_label(1_500_000), "1.5 s");
    }

    // ── The end-to-end run (§8) ────────────────────────────────────────────
    //
    // These build a real fixture with ffmpeg, walk it through the real
    // pipeline on a real GPU, and read the answer back with ffprobe. They skip
    // themselves — loudly — where there is no ffmpeg or no adapter, because
    // the thing under test is the pipeline, not CI's hardware.

    fn have_ffmpeg() -> bool {
        Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    fn headless() -> Option<(egui_wgpu::wgpu::Device, egui_wgpu::wgpu::Queue)> {
        use egui_wgpu::wgpu;
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let adapter =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
                .ok()?;
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()
    }

    /// A 3 s 320×240 25 fps `testsrc` with a tone, keyframed every second.
    fn fixture(dir: &Path) -> PathBuf {
        let dest = dir.join("clip.mp4");
        let ok = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=0x909090:size=320x240:rate=25:duration=3",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=3",
                "-c:v",
                "libx264",
                "-crf",
                "12",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "25",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(&dest)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "building the fixture");
        dest
    }

    fn probe(path: &Path, entries: &str) -> String {
        let out = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                entries,
                "-of",
                "default=nw=1",
            ])
            .arg(path)
            .output()
            .expect("ffprobe");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn field(text: &str, key: &str) -> f64 {
        text.lines()
            .find_map(|l| l.strip_prefix(key)?.parse::<f64>().ok())
            .unwrap_or_else(|| panic!("no {key} in {text:?}"))
    }

    /// One decoded RGB frame of `path` at `at` seconds, as raw bytes.
    fn frame_rgb(path: &Path, at: f64, dir: &Path) -> Vec<u8> {
        let raw = dir.join(format!("probe-{}.rgb", (at * 1000.0) as i64));
        let ok = Command::new("ffmpeg")
            .args(["-hide_banner", "-v", "error", "-y", "-ss"])
            .arg(format!("{at}"))
            .arg("-i")
            .arg(path)
            .args(["-frames:v", "1", "-pix_fmt", "rgb24", "-f", "rawvideo"])
            .arg(&raw)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "decoding a frame of {}", path.display());
        std::fs::read(&raw).expect("reading the decoded frame")
    }

    fn mean_luma(rgb: &[u8]) -> f64 {
        let n = (rgb.len() / 3).max(1) as f64;
        rgb.as_chunks::<3>()
            .0
            .iter()
            .map(|p| 0.2126 * p[0] as f64 + 0.7152 * p[1] as f64 + 0.0722 * p[2] as f64)
            .sum::<f64>()
            / n
    }

    fn base_plan(src: &Path, dest: PathBuf, segments: Vec<Range>) -> Plan {
        Plan {
            src: src.to_path_buf(),
            dest,
            segments,
            duration_us: 3_000_000,
            crop: None,
            orient: dlv_doc::Orientation::Normal,
            grade: GradeParams::default(),
            annots: Vec::new(),
            source_size: (320, 240),
            fps: (25, 1),
            has_video: true,
            has_audio: true,
            gain_db: 0.0,
            container: Container::Mp4,
            video_crf: Container::Mp4.default_crf(),
            audio_q: 0,
            mode: Mode::Exact,
        }
    }

    /// §6 M5's headline: trim to one second, export exactly, and the file that
    /// comes out is one second of 320×240 — and a graded one is visibly
    /// brighter, through the same pipeline the preview draws with.
    #[test]
    fn an_exact_export_lands_the_right_length_and_the_grade() {
        if !have_ffmpeg() {
            eprintln!("an_exact_export: no ffmpeg — skipped");
            return;
        }
        let Some((device, queue)) = headless() else {
            eprintln!("an_exact_export: no wgpu adapter — skipped");
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let src = fixture(dir.path());

        // 1 s – 2 s, exact.
        let dest = dir.path().join("clip-v1.mp4");
        let plan = base_plan(&src, dest.clone(), vec![(1_000_000, 2_000_000)]);
        let mut seen = 0.0f32;
        run(&plan, Some(&device), Some(&queue), &mut |p| {
            seen = seen.max(p);
            true
        })
        .expect("the exact export");
        assert!(dest.exists());
        assert!(seen > 0.9, "progress only reached {seen}");

        let info = probe(&dest, "format=duration:stream=width,height,nb_frames");
        assert_eq!(field(&info, "width="), 320.0);
        assert_eq!(field(&info, "height="), 240.0);
        // One second at 25 fps, ±1 frame.
        let frames = field(&info, "nb_frames=");
        assert!(
            (frames - 25.0).abs() <= 1.0,
            "{frames} frames, wanted 25 ±1"
        );
        let dur = field(&info, "duration=");
        assert!((dur - 1.0).abs() <= 0.04, "{dur} s, wanted 1.0 ±1 frame");

        // The same cut, one stop brighter. sRGB 144 doubled in linear light is
        // 197 — M4's number, from the same shader.
        let graded_dest = dir.path().join("clip-graded.mp4");
        let mut graded = base_plan(&src, graded_dest.clone(), vec![(1_000_000, 2_000_000)]);
        graded.grade.exposure = 1.0;
        run(&graded, Some(&device), Some(&queue), &mut |_| true).expect("the graded export");

        let plain = mean_luma(&frame_rgb(&dest, 0.2, dir.path()));
        let bright = mean_luma(&frame_rgb(&graded_dest, 0.2, dir.path()));
        assert!(
            (plain - 144.0).abs() < 3.0,
            "the ungraded export should still be the source's 144, got {plain:.1}"
        );
        assert!(
            (bright - 197.0).abs() < 4.0,
            "+1 stop of exposure on 144 should be ~197, got {bright:.1}"
        );
    }

    /// §the video annotations: a mark reaches the **file**, on the frames its
    /// window covers and on no others. The one test that runs the whole path —
    /// the shader, the tiny-skia rasterizer and ffmpeg — end to end.
    #[test]
    fn an_annotation_reaches_only_the_frames_its_window_covers() {
        use dlv_doc::edit::{Annot, AnnotOp, Rect as ARect, Span, Style};

        if !have_ffmpeg() {
            eprintln!("an_annotation_reaches: no ffmpeg — skipped");
            return;
        }
        let Some((device, queue)) = headless() else {
            eprintln!("an_annotation_reaches: no wgpu adapter — skipped");
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let src = fixture(dir.path());
        let dest = dir.path().join("clip-annot.mp4");
        let mut plan = base_plan(&src, dest.clone(), vec![(0, 1_000_000)]);
        // A red box whose stroke is wide enough to fill the frame, up for the
        // first half second only.
        plan.annots = vec![Annot::timed(
            AnnotOp::Rect {
                rect: ARect::from_size(320.0, 240.0),
                style: Style {
                    color: [255, 0, 0, 255],
                    width: 400.0,
                },
                angle: 0.0,
            },
            Span {
                start_us: 0,
                end_us: 500_000,
            },
        )];
        run(&plan, Some(&device), Some(&queue), &mut |_| true).expect("the annotated export");

        let mean_red = |rgb: &[u8]| {
            let n = (rgb.len() / 3).max(1) as f64;
            rgb.as_chunks::<3>()
                .0
                .iter()
                .map(|p| p[0] as f64)
                .sum::<f64>()
                / n
        };
        let early = mean_red(&frame_rgb(&dest, 0.2, dir.path()));
        let late = mean_red(&frame_rgb(&dest, 0.8, dir.path()));
        assert!(
            early > 200.0,
            "the mark is not on the early frame: {early:.1}"
        );
        assert!(
            (late - 144.0).abs() < 6.0,
            "the mark outlived its window: {late:.1}"
        );
    }

    /// A crop changes the output's dimensions and nothing else about it.
    #[test]
    fn a_cropped_export_comes_out_the_size_of_the_crop() {
        if !have_ffmpeg() {
            eprintln!("a_cropped_export: no ffmpeg — skipped");
            return;
        }
        let Some((device, queue)) = headless() else {
            eprintln!("a_cropped_export: no wgpu adapter — skipped");
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let src = fixture(dir.path());
        let dest = dir.path().join("clip-crop.mp4");
        let mut plan = base_plan(&src, dest.clone(), vec![(0, 1_000_000)]);
        plan.crop = Some(Rect {
            x0: 40.0,
            y0: 30.0,
            x1: 200.0,
            y1: 150.0,
        });
        run(&plan, Some(&device), Some(&queue), &mut |_| true).expect("the cropped export");
        let info = probe(&dest, "stream=width,height");
        assert_eq!(field(&info, "width="), 160.0);
        assert_eq!(field(&info, "height="), 120.0);
    }

    /// `C`: the copy snaps to keyframes (one per second in the fixture) and is
    /// fast, because it never decodes a frame.
    #[test]
    fn a_stream_copy_snaps_to_keyframes_and_is_quick() {
        if !have_ffmpeg() {
            eprintln!("a_stream_copy: no ffmpeg — skipped");
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let src = fixture(dir.path());
        let dest = dir.path().join("clip-copy.mp4");
        // 1.2 s – 1.7 s asks for half a second inside one GOP; the copy has to
        // grow it to the whole GOP, 1.0 – 2.0.
        let mut plan = base_plan(&src, dest.clone(), vec![(1_200_000, 1_700_000)]);
        plan.mode = Mode::StreamCopy;
        let t = std::time::Instant::now();
        let outcome = run(&plan, None, None, &mut |_| true).expect("the stream copy");
        let elapsed = t.elapsed();
        // 300 ms out and 200 ms in; the toast reports the worse of the two.
        assert_eq!(outcome.snap_us, Some(300_000));
        assert!(dest.exists());
        // A copy is I/O, not an encode — the §6 M5 target is under a second.
        assert!(elapsed.as_secs_f32() < 1.0, "the copy took {elapsed:?}");
        let dur = field(&probe(&dest, "stream=duration"), "duration=");
        assert!((dur - 1.0).abs() < 0.25, "{dur} s, wanted about one GOP");
    }

    /// An audio-only save never opens a GPU and keeps the source's format.
    #[test]
    fn an_audio_trim_needs_no_gpu() {
        if !have_ffmpeg() {
            eprintln!("an_audio_trim: no ffmpeg — skipped");
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let src = fixture(dir.path());
        let dest = dir.path().join("tone-v1.m4a");
        let mut plan = base_plan(&src, dest.clone(), vec![(500_000, 2_000_000)]);
        plan.has_video = false;
        plan.container = Container::Audio(AudioOnly::M4a);
        run(&plan, None, None, &mut |_| true).expect("the audio trim");
        let info = probe(&dest, "format=duration:stream=codec_type,codec_name");
        assert!(info.contains("codec_type=audio"));
        assert!(!info.contains("codec_type=video"));
        let dur = field(&info, "duration=");
        assert!((dur - 1.5).abs() < 0.1, "{dur} s, wanted 1.5");
    }

    /// Every frame cut away is an error, not an empty file.
    #[test]
    fn cutting_everything_refuses_rather_than_writing_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let plan = base_plan(
            Path::new("/nonexistent.mp4"),
            dir.path().join("out.mp4"),
            Vec::new(),
        );
        let err = run(&plan, None, None, &mut |_| true).expect_err("should refuse");
        assert!(err.contains("every frame has been cut"), "{err}");
        assert!(!dir.path().join("out.mp4").exists());
    }

    /// **Cancel is not the progress bar's passenger.** `expected_frames` is an
    /// estimate; here the plan's rate underestimates it by 25×, so the fraction
    /// pins at 1.0 after two frames and the reporting delta never opens again.
    /// The walk must still be asking whether to stop — before the fix the whole
    /// tail of the encode ran on with `Cancel` pressed.
    #[test]
    fn a_cancel_lands_even_once_the_progress_has_pinned_at_one() {
        if !have_ffmpeg() {
            eprintln!("a_cancel_lands: no ffmpeg — skipped");
            return;
        }
        let Some((device, queue)) = headless() else {
            eprintln!("a_cancel_lands: no wgpu adapter — skipped");
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let src = fixture(dir.path());
        let dest = dir.path().join("clip-cancelled.mp4");
        let mut plan = base_plan(&src, dest.clone(), vec![(0, 3_000_000)]);
        plan.fps = (1, 1); // 75 frames to walk, an estimate of 3

        let mut calls = 0u32;
        let err = run(&plan, Some(&device), Some(&queue), &mut |_| {
            calls += 1;
            calls < 10
        })
        .expect_err("the cancel should unwind");
        assert!(is_cancelled(&err), "{err}");
        // Asked once a frame: the tenth call is the tenth frame, long before
        // the seventy-fifth.
        assert_eq!(calls, 10);
        // A cancelled save leaves nothing behind — not the output, not the
        // `.part` (`Scratch`'s `Drop`).
        assert!(!dest.exists());
        let part = dir.path().join("clip-cancelled.mp4.part");
        assert!(!part.exists());
    }
}
