//! G-code toolpaths (§6 M14): what a slicer wrote, drawn as the lines it will
//! actually extrude.
//!
//! **It is polylines, not a simulation.** §6 M14 settles that: nothing here
//! models a nozzle's width, a layer's shape or the order the printer will get
//! to things in. What a `.gcode` *is*, for a viewer, is a list of moves — and
//! the ones that matter are the ones with filament coming out. A travel move is
//! the printer getting somewhere, not the object, so travels are parsed and
//! then dropped on the floor.
//!
//! **Two dialects and one parser.** Absolute and relative positioning (`G90` /
//! `G91`), absolute and relative extrusion (`M82` / `M83`), millimeters and
//! inches (`G21` / `G20`), and `G92`'s "you are here" — every slicer on this
//! machine writes some combination of those five, and the state machine is the
//! whole difference between them. A move is **extruding** when its `E` goes
//! *up*: a retraction is negative and is a travel with the filament pulled
//! back, which is exactly what one looks like in the file.
//!
//! **The facts come out of the comments, because that is where they are.** A
//! slicer knows how long the print takes and how many grams it costs, and it
//! writes both into a comment header or footer that nothing else reads.
//! PrusaSlicer writes `; filament used [g] = 4.66`, Bambu Studio and
//! OrcaSlicer write `; filament used [g] : 4.66`, and both spellings are one
//! `split_once` apart. Anything the file does not say is `None` rather than a
//! number computed from something else — a viewer quoting its own estimate of a
//! print time would be a viewer inventing one.

use std::collections::BTreeMap;
use std::path::Path;

use crate::{DocError, Result};

/// The extensions a toolpath is spelled with (§6 M14). `.g` is in the list
/// because a handful of firmwares still write it, and the sanity check below is
/// what makes so short and generic a name safe to claim.
pub const GCODE_EXTENSIONS: &[&str] = &["gcode", "gco", "g"];

/// Z values are grouped onto a lattice this fine before they count as a layer.
/// A micron: finer than any slicer's layer height by two orders of magnitude,
/// and coarse enough that a float printed with three decimals lands in one
/// bucket rather than two. It is `model.rs`'s `WELD_MM` bargain, at the
/// resolution a layer is actually discussed at.
const LAYER_LATTICE_MM: f64 = 0.001;

/// One extruded move: where it went from, where it went to, which layer it
/// belongs to, and how fast the printer was told to do it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Extrusion {
    pub a: [f32; 3],
    pub b: [f32; 3],
    /// Index into [`Toolpath::layer_z`].
    pub layer: u32,
    /// The feed rate in force for this move, **millimeters per second** — the
    /// `F` word divided by sixty, since G-code states feeds per minute and
    /// nobody discusses a print in mm/min.
    pub feed_mm_s: f32,
}

impl Extrusion {
    /// How far the nozzle travels drawing this, in millimeters.
    pub fn length_mm(&self) -> f32 {
        let d = [
            self.b[0] - self.a[0],
            self.b[1] - self.a[1],
            self.b[2] - self.a[2],
        ];
        (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt()
    }

    /// How long the printer spends on it, in microseconds — length over feed,
    /// which is the whole of the clock (see [`Toolpath::total_us`]).
    pub fn duration_us(&self) -> i64 {
        let feed = self.feed_mm_s.max(MIN_FEED_MM_S);
        let us = (self.length_mm() / feed) as f64 * 1_000_000.0;
        // A coordinate of `1e30` makes the length infinite and two of them
        // make it NaN: neither is a time, so both are held inside the clock.
        if us.is_nan() {
            0
        } else {
            us.clamp(0.0, MAX_CLOCK_US as f64) as i64
        }
    }
}

/// The feed a move gets when the file has not said one yet — 30 mm/s, which is
/// a conservative real print speed and matters only for the handful of moves
/// before a slicer's first `F` word (in practice: none, since every slicer puts
/// one on the first move).
const DEFAULT_FEED_MM_S: f32 = 30.0;

/// The floor a stated feed is clamped to. `F0` is a real thing to find in a
/// file and it would otherwise be a move of infinite duration.
const MIN_FEED_MM_S: f32 = 0.1;

/// The latest the print's clock runs to: a hundred years, in microseconds.
/// Far past any print, and far enough below `i64::MAX` that the transport's
/// own arithmetic on a time cannot overflow.
const MAX_CLOCK_US: i64 = 100 * 365 * 24 * 3600 * 1_000_000;

/// The largest G-code file read into memory. A long print is tens of
/// megabytes; past this the file is refused before any of it is read.
pub(crate) const MAX_FILE: u64 = 1 << 30;

/// A parsed toolpath: the extrusions, the layers they are on, and whatever the
/// slicer said about the print in its comments.
#[derive(Debug, Clone, Default)]
pub struct Toolpath {
    pub extrusions: Vec<Extrusion>,
    /// Every distinct layer height, ascending. `layer` indexes it.
    pub layer_z: Vec<f32>,
    pub facts: GcodeFacts,
    /// **The print's clock** (the review's third item): the microsecond each
    /// extrusion *ends* at, cumulative from zero. Built at parse, because the
    /// only thing it needs is the two things an [`Extrusion`] already carries —
    /// its length and its feed — and a transport that recomputed it on every
    /// scrub would be doing a linear walk of a million segments per frame.
    ///
    /// One `i64` an extrusion. It rides beside the extrusions rather than
    /// inside them so the vertex upload can still hand `extrusions` straight to
    /// the GPU as a packed slice.
    pub ends_us: Vec<i64>,
    /// **Where each layer begins**: the index of the first extrusion printed on
    /// layer `l`, built at parse for the reason `ends_us` is.
    ///
    /// It exists because of a frame time. `layer_start_us` used to walk the
    /// extrusions looking for the first one on a layer, and the timeline lane
    /// asks it for *every* layer, every frame — which is `layers × extrusions`
    /// and was sixty-five milliseconds a frame on a 300 000-segment file: an
    /// orbit at fifteen frames a second on a file the same part orbits fine as
    /// a mesh. Four bytes a layer buys it back (2026-08-08's log entry).
    ///
    /// `u32::MAX` for a layer nothing was extruded on, which a parsed file
    /// cannot have — a layer exists *because* something was printed on it.
    pub layer_first: Vec<u32>,
}

impl Toolpath {
    /// The axis-aligned bounds of everything that gets extruded, `None` for a
    /// file with no extrusions in it. Travels are deliberately not in it: a
    /// printer that parks its head at 250 mm would otherwise frame the camera
    /// around a place nothing is printed.
    pub fn bounds(&self) -> Option<([f32; 3], [f32; 3])> {
        let first = self.extrusions.first()?;
        let (mut lo, mut hi) = (first.a, first.a);
        for e in &self.extrusions {
            for p in [e.a, e.b] {
                for a in 0..3 {
                    lo[a] = lo[a].min(p[a]);
                    hi[a] = hi[a].max(p[a]);
                }
            }
        }
        Some((lo, hi))
    }

    pub fn layer_count(&self) -> usize {
        self.layer_z.len()
    }

    /// The layer height the *file* turned out to have: the median gap between
    /// consecutive layers, which is right for a print with a thicker first
    /// layer and for one with a variable-height stretch in the middle, where a
    /// mean is wrong for both. `None` for a single-layer file, which has no gap
    /// to measure.
    ///
    /// The slicer's own declared height ([`GcodeFacts::layer_height_mm`]) is
    /// kept separately and preferred where it exists — it is what was *asked*
    /// for, and this is what was written.
    pub fn measured_layer_height(&self) -> Option<f32> {
        if self.layer_z.len() < 2 {
            return None;
        }
        let mut gaps: Vec<f32> = self
            .layer_z
            .windows(2)
            .map(|w| w[1] - w[0])
            .filter(|g| *g > 0.0)
            .collect();
        if gaps.is_empty() {
            return None;
        }
        gaps.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        Some(gaps[gaps.len() / 2])
    }

    /// The layer height to print in the `i` bar: what the slicer said, or what
    /// the moves measure.
    pub fn layer_height_mm(&self) -> Option<f32> {
        self.facts
            .layer_height_mm
            .or_else(|| self.measured_layer_height())
    }

    // ── The clock (the review's third item) ────────────────────────────────
    //
    // **It is the printer's own time, derived from the file's feed rates**, and
    // not path length. Length would have been one line and would have been a
    // lie of a familiar kind: a 200 mm/s infill pass and a 25 mm/s outer wall
    // are the same distance and are not the same part of the print, so a
    // scrubber built on length would run fastest exactly where the printer is
    // slowest. Feed-derived time is what makes the number on the strip a *print
    // time* — minutes somebody can compare against the slicer's own estimate.
    //
    // What it deliberately is **not**: a simulation. Travels are not in it (they
    // are not in the file's drawn geometry either, §6 M14), and neither is
    // acceleration, jerk, or the pause while a layer's fan spins up. So the
    // total runs short of the slicer's estimate — on `zc-print-24l.gcode` by
    // about a third — and the honest place to say so is here and in the log,
    // not by scaling the number until it matches something.

    /// The whole print, in microseconds. Zero for a file with nothing in it.
    pub fn total_us(&self) -> i64 {
        self.ends_us.last().copied().unwrap_or(0)
    }

    /// When extrusion `i` starts.
    pub fn start_us(&self, i: usize) -> i64 {
        if i == 0 {
            0
        } else {
            self.ends_us.get(i - 1).copied().unwrap_or(0)
        }
    }

    /// **Where the nozzle is at `us`**: how many extrusions are finished, and
    /// how far through the next one the head has got, 0..1.
    ///
    /// The fraction is what draws the move *in flight* — the segment being laid
    /// down right now, partly there. It is the one thing that turns a reveal
    /// into a printer: without it the last line pops into existence whole, and
    /// with it the nozzle has a position.
    pub fn at_us(&self, us: i64) -> (usize, f32) {
        if self.ends_us.is_empty() {
            return (0, 0.0);
        }
        let us = us.clamp(0, self.total_us());
        // The end of the print is all of it drawn and nothing in flight.
        if us >= self.total_us() {
            return (self.ends_us.len(), 0.0);
        }
        let i = self.ends_us.partition_point(|end| *end <= us);
        let (start, end) = (self.start_us(i), self.ends_us[i]);
        let span = (end - start).max(1);
        (i, ((us - start) as f64 / span as f64) as f32)
    }

    /// The time an extrusion first appears on a given layer — what `PgUp`/
    /// `PgDn` land on, and where the timeline's boundaries are drawn.
    ///
    /// `None` for a layer index with no extrusions on it, which cannot happen
    /// for a parsed file (a layer exists *because* something was extruded on
    /// it) and is answered rather than asserted.
    pub fn layer_start_us(&self, layer: usize) -> Option<i64> {
        // O(1) off [`Toolpath::layer_first`], which is the whole point of that
        // array: this is asked once per layer per frame by the timeline lane.
        let i = self.layer_first.get(layer).copied()?;
        if i == u32::MAX {
            return None;
        }
        Some(self.start_us(i as usize))
    }

    /// Which layer is being printed at `us`.
    pub fn layer_at_us(&self, us: i64) -> usize {
        let (i, _) = self.at_us(us);
        let i = i.min(self.extrusions.len().saturating_sub(1));
        self.extrusions
            .get(i)
            .map(|e| e.layer as usize)
            .unwrap_or(0)
    }

    /// Every layer's start, as a fraction of the whole print — what the
    /// timeline lane draws its ticks at.
    pub fn layer_fractions(&self) -> Vec<f32> {
        let total = self.total_us();
        if total <= 0 {
            return Vec::new();
        }
        (0..self.layer_count())
            .filter_map(|l| self.layer_start_us(l))
            .map(|us| (us as f64 / total as f64) as f32)
            .collect()
    }
}

/// What the slicer's comments claim about the print.
///
/// Every field is `Option` and every one of them is read rather than derived:
/// a file that does not say how many grams it costs gets no grams field, not a
/// guess made from the extrusion length and a filament diameter nobody stated.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GcodeFacts {
    /// The `generated by` line, trimmed to the program and its version.
    pub slicer: Option<String>,
    pub filament_g: Option<f64>,
    pub filament_mm: Option<f64>,
    /// The estimate as the slicer worded it — "1h 4m 12s", "1h 4m". Kept as
    /// text on purpose: it is a *quotation*, and re-formatting somebody's
    /// estimate into another shape is how a number acquires a false precision.
    pub print_time: Option<String>,
    /// The declared layer height, from `; layer_height = 0.2`.
    pub layer_height_mm: Option<f32>,
}

impl GcodeFacts {
    /// "4.7 g" — the filament field, in whichever unit the file gave.
    pub fn filament_field(&self) -> Option<String> {
        if let Some(g) = self.filament_g {
            return Some(format!("{g:.1} g"));
        }
        // Meters, because a slicer's millimeter figure is five digits long and
        // filament is bought and discussed by the meter.
        self.filament_mm.map(|mm| format!("{:.2} m", mm / 1000.0))
    }
}

/// Is this file a toolpath? **The extension proposes and the content decides.**
///
/// `.g` is three characters of nothing in particular and `.gcode` is a name
/// anybody could give a text file, so the extension is necessary and not
/// sufficient: the head must also contain a line that begins with a G or M
/// word, which is what every toolpath ever written does inside its first few
/// lines and what no prose file does at the start of a line. Comments and blank
/// lines are skipped over — a slicer writes forty of them before the first
/// move — and only the first [`SNIFF_LINES`] lines are read, since the answer
/// is always in them.
pub fn sniff(head: &[u8], path: &Path) -> bool {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    if !ext.is_some_and(|e| GCODE_EXTENSIONS.contains(&e.as_str())) {
        return false;
    }
    let text = String::from_utf8_lossy(head);
    text.lines().take(SNIFF_LINES).any(is_command_line)
}

const SNIFF_LINES: usize = 400;

/// Does this line start a G-code command — `G1 X…`, `M104 S200`, `T0`? The word
/// is a letter and a number, which is the whole of the format's grammar.
fn is_command_line(line: &str) -> bool {
    let line = line.trim_start();
    let mut chars = line.chars();
    let Some(letter) = chars.next() else {
        return false;
    };
    if !matches!(letter.to_ascii_uppercase(), 'G' | 'M' | 'T') {
        return false;
    }
    let digits = chars.take_while(|c| c.is_ascii_digit()).count();
    digits > 0
}

/// Read and parse `path`.
pub fn load(path: &Path) -> Result<Toolpath> {
    let bytes = crate::read_capped(path, MAX_FILE, "G-code file")?;
    let path_owned = path.display().to_string();
    let toolpath = parse(&String::from_utf8_lossy(&bytes));
    if toolpath.extrusions.is_empty() {
        return Err(DocError::Refused(format!(
            "{path_owned}: a G-code file with no extruding moves in it — there is nothing to draw"
        )));
    }
    Ok(toolpath)
}

/// The state a toolpath is read with. Every field of it is something a line in
/// the file can change, which is why the parser is a struct rather than a fold.
struct Machine {
    pos: [f64; 3],
    e: f64,
    absolute: bool,
    /// Extrusion is tracked separately from position because `M82`/`M83` are
    /// separate from `G90`/`G91`, and a slicer that writes relative extrusion
    /// with absolute moves (which PrusaSlicer does by default) is the common
    /// case rather than the exotic one.
    absolute_e: bool,
    /// `G20` sets inches. Rare on a printer and free to honor.
    to_mm: f64,
    /// The last `F` word, in mm/s. It is *modal* like everything else in
    /// G-code: a slicer states a feed once and every move after it runs at that
    /// speed until another one says otherwise, which is why it lives on the
    /// machine and not on the line.
    feed_mm_s: f32,
}

impl Default for Machine {
    fn default() -> Machine {
        Machine {
            pos: [0.0; 3],
            e: 0.0,
            // Marlin powers up in absolute positioning with absolute extrusion,
            // and a file that means otherwise says so.
            absolute: true,
            absolute_e: true,
            to_mm: 1.0,
            feed_mm_s: DEFAULT_FEED_MM_S,
        }
    }
}

/// Parse the whole of a toolpath's text.
pub fn parse(text: &str) -> Toolpath {
    let mut m = Machine::default();
    let mut facts = GcodeFacts::default();
    // Keyed on the z lattice so a layer is one bucket however the number was
    // printed; the values are filled in with the final indices at the end.
    let mut layers: BTreeMap<i64, f32> = BTreeMap::new();
    let mut raw: Vec<([f32; 3], [f32; 3], i64, f32)> = Vec::new();

    for line in text.lines() {
        let (code, comment) = split_comment(line);
        if let Some(c) = comment {
            read_fact(c, &mut facts);
        }
        let code = code.trim();
        if code.is_empty() {
            continue;
        }
        let Some(word) = word(code) else { continue };
        match word.as_str() {
            "G0" | "G1" => {
                let from = m.pos;
                let mut extruding = false;
                let mut moved = false;
                for (letter, value) in params(code) {
                    match letter {
                        'X' | 'Y' | 'Z' => {
                            let axis = match letter {
                                'X' => 0,
                                'Y' => 1,
                                _ => 2,
                            };
                            let v = value * m.to_mm;
                            m.pos[axis] = if m.absolute { v } else { m.pos[axis] + v };
                            moved = true;
                        }
                        'E' => {
                            // Up is extrusion, down is a retraction — and a
                            // retraction is a travel with the filament pulled
                            // back, which is why the *sign* decides rather than
                            // the presence of the letter.
                            let delta = if m.absolute_e {
                                let v = value * m.to_mm;
                                let d = v - m.e;
                                m.e = v;
                                d
                            } else {
                                let d = value * m.to_mm;
                                m.e += d;
                                d
                            };
                            extruding |= d_is_positive(delta);
                        }
                        // Modal, and stated per *minute*: `F1800` is 30 mm/s.
                        // It is honored on travels too — an `F` on a travel is
                        // still the machine's current feed when the next
                        // extruding move arrives without one of its own.
                        'F' => {
                            let mm_s = (value * m.to_mm / 60.0) as f32;
                            if mm_s > 0.0 {
                                m.feed_mm_s = mm_s;
                            }
                        }
                        _ => {}
                    }
                }
                if extruding && moved && from != m.pos {
                    let z = m.pos[2];
                    let key = (z / LAYER_LATTICE_MM).round() as i64;
                    layers.entry(key).or_insert(z as f32);
                    raw.push((as_f32(from), as_f32(m.pos), key, m.feed_mm_s));
                }
            }
            // "You are here" — no movement, just a new origin for the numbers
            // that follow. A slicer resets `E` with it on every layer when it
            // is writing absolute extrusion, and a parser that missed it would
            // read the whole next layer as one enormous retraction.
            "G92" => {
                for (letter, value) in params(code) {
                    match letter {
                        'X' => m.pos[0] = value * m.to_mm,
                        'Y' => m.pos[1] = value * m.to_mm,
                        'Z' => m.pos[2] = value * m.to_mm,
                        'E' => m.e = value * m.to_mm,
                        _ => {}
                    }
                }
            }
            "G20" => m.to_mm = 25.4,
            "G21" => m.to_mm = 1.0,
            "G90" => m.absolute = true,
            "G91" => m.absolute = false,
            "M82" => m.absolute_e = true,
            "M83" => m.absolute_e = false,
            // `G28` homes: the head goes to zero on whichever axes are named,
            // and on all three when none are.
            "G28" => {
                let named: Vec<char> = params(code).into_iter().map(|(l, _)| l).collect();
                for (axis, letter) in ['X', 'Y', 'Z'].iter().enumerate() {
                    if named.is_empty() || named.contains(letter) {
                        m.pos[axis] = 0.0;
                    }
                }
            }
            _ => {}
        }
    }

    // The lattice keys are already ascending (a `BTreeMap`), so the layer index
    // is the position in the walk and the z list comes out sorted for free.
    let index: BTreeMap<i64, u32> = layers
        .keys()
        .enumerate()
        .map(|(i, k)| (*k, i as u32))
        .collect();
    let layer_z: Vec<f32> = layers.values().copied().collect();
    let extrusions: Vec<Extrusion> = raw
        .into_iter()
        .map(|(a, b, key, feed_mm_s)| Extrusion {
            a,
            b,
            layer: index.get(&key).copied().unwrap_or(0),
            feed_mm_s,
        })
        .collect();
    // The clock, accumulated once (see `Toolpath::total_us`).
    let mut clock = 0i64;
    let ends_us = extrusions
        .iter()
        .map(|e| {
            clock = clock
                .saturating_add(e.duration_us().max(1))
                .min(MAX_CLOCK_US);
            clock
        })
        .collect();
    // Where each layer begins, in one walk (see `Toolpath::layer_first`): the
    // *first* extrusion printed on it, which is what a scrub to "layer 12"
    // means even in a file that comes back down to a layer later.
    let mut layer_first = vec![u32::MAX; layer_z.len()];
    for (i, e) in extrusions.iter().enumerate() {
        let slot = &mut layer_first[e.layer as usize];
        if *slot == u32::MAX {
            *slot = i as u32;
        }
    }
    Toolpath {
        extrusions,
        layer_z,
        facts,
        ends_us,
        layer_first,
    }
}

/// A move of less than a nanometer of filament is the encoder's rounding, not
/// an extrusion.
fn d_is_positive(delta: f64) -> bool {
    delta > 1.0e-6
}

fn as_f32(p: [f64; 3]) -> [f32; 3] {
    [p[0] as f32, p[1] as f32, p[2] as f32]
}

/// Split a line at its `;`, giving the code before it and the comment after.
fn split_comment(line: &str) -> (&str, Option<&str>) {
    match line.split_once(';') {
        Some((code, comment)) => (code, Some(comment)),
        None => (line, None),
    }
}

/// The command word at the start of a line — `G1`, `M104` — upper-cased, with
/// the leading zeros of `G01` normalized away so `G01` and `G1` are one word.
fn word(code: &str) -> Option<String> {
    let mut chars = code.trim_start().chars();
    let letter = chars.next()?.to_ascii_uppercase();
    if !letter.is_ascii_alphabetic() {
        return None;
    }
    let digits: String = chars.take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let n: u32 = digits.parse().ok()?;
    Some(format!("{letter}{n}"))
}

/// Every `X12.3`-shaped parameter on a line, after the command word.
///
/// Scanned character by character rather than split on whitespace, because
/// **the spaces are optional**: `G1X10.5Y2` is as valid as `G1 X10.5 Y2` and
/// some firmwares' own output leaves them out. The command word is the first
/// pair the scan finds and is dropped here, having already been read by
/// [`word`].
fn params(code: &str) -> Vec<(char, f64)> {
    let bytes: Vec<char> = code.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        i += 1;
        if !c.is_ascii_alphabetic() {
            continue;
        }
        let start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_digit()
                || bytes[i] == '.'
                || ((bytes[i] == '-' || bytes[i] == '+') && i == start))
        {
            i += 1;
        }
        let number: String = bytes[start..i].iter().collect();
        if let Ok(v) = number.parse::<f64>() {
            out.push((c.to_ascii_uppercase(), v));
        }
    }
    // The first pair is the command itself.
    if !out.is_empty() {
        out.remove(0);
    }
    out
}

/// Read one comment line for anything the `i` bar can say (§6 M14).
///
/// PrusaSlicer separates its keys with ` = ` and Bambu/Orca with ` : `; both
/// are `key<sep>value` with whitespace either side, so one split serves both
/// and the *key* is what tells them apart from prose.
fn read_fact(comment: &str, facts: &mut GcodeFacts) {
    let comment = comment.trim();
    // The header line is the one fact that is not a `key = value` at all —
    // PrusaSlicer and Orca both write `generated by <program> <version> on
    // <date>` as prose — so it is read as a prefix before the split is tried.
    let lower = comment.to_ascii_lowercase();
    for prefix in ["generated by ", "generated with "] {
        if let Some(rest) = lower.starts_with(prefix).then(|| &comment[prefix.len()..]) {
            if facts.slicer.is_none() {
                // Everything up to the date, which is a fact about when the
                // file was written and is already a row of its own.
                let name = rest.split(" on ").next().unwrap_or(rest);
                facts.slicer = Some(name.trim().to_string());
            }
            return;
        }
    }
    let Some((key, value)) = comment.split_once('=').or_else(|| comment.split_once(':')) else {
        return;
    };
    let key = key.trim().to_ascii_lowercase();
    let value = value.trim();
    if value.is_empty() {
        return;
    }
    match key.as_str() {
        // PrusaSlicer and Orca both write this header line first.
        "filament used [g]" | "total filament used [g]" => {
            facts.filament_g = facts.filament_g.or_else(|| first_number(value));
        }
        "filament used [mm]" => {
            facts.filament_mm = facts.filament_mm.or_else(|| first_number(value));
        }
        // Prusa's wording, then Bambu/Orca's two.
        "estimated printing time (normal mode)"
        | "model printing time"
        | "total estimated time" => {
            if facts.print_time.is_none() {
                // **Cut at the semicolon.** Orca and Bambu write *both* figures
                // on one line — `; model printing time: 3m 20s; total estimated
                // time: 5m 51s` — and the value handed here is everything after
                // the first colon, so the whole line came through as the
                // estimate and ran the info bar off its own left edge. The
                // quotation rule (§6 M14: the estimate is kept as the slicer's
                // own words) is about *formatting*, not about swallowing a
                // second sentence.
                let quoted = value.split(';').next().unwrap_or(value).trim();
                if !quoted.is_empty() {
                    facts.print_time = Some(quoted.to_string());
                }
            }
        }
        "layer_height" | "layer height" => {
            facts.layer_height_mm = facts
                .layer_height_mm
                .or_else(|| first_number(value).map(|v| v as f32));
        }
        _ => {}
    }
}

/// The first number in a value, so `4.66` and `4.66g` and `0.5 m` all answer.
fn first_number(value: &str) -> Option<f64> {
    let mut out = String::new();
    for c in value.chars() {
        if c.is_ascii_digit() || c == '.' || (c == '-' && out.is_empty()) {
            out.push(c);
        } else if !out.is_empty() {
            break;
        }
    }
    out.parse().ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A three-layer square spiral in the shape a slicer writes: a comment
    /// header with the facts in it, relative extrusion, a travel between
    /// layers, and one retraction that must not draw a line.
    ///
    /// **Written by the test** (§6 M14, and the `q-form.pdf` rule): a real
    /// sliced file is a megabyte of somebody else's settings, and everything
    /// this asserts would then be a fact about that file rather than about the
    /// parser.
    pub(crate) fn sample() -> String {
        let mut s = String::new();
        s.push_str("; generated by PrusaSlicer 2.7.4 on 2026-08-08\n");
        s.push_str("; layer_height = 0.2\n");
        s.push_str("M83 ; relative extrusion\n");
        s.push_str("G21 ; millimeters\n");
        s.push_str("G90\n");
        s.push_str("G28 ; home\n");
        for layer in 0..3 {
            let z = 0.2 + 0.2 * layer as f64;
            s.push_str(&format!("G1 Z{z:.1} F1200 ; layer change\n"));
            s.push_str("G1 X10 Y10 F9000 ; travel to the start\n");
            for (x, y) in [(20.0, 10.0), (20.0, 20.0), (10.0, 20.0), (10.0, 10.0)] {
                s.push_str(&format!("G1 X{x:.1} Y{y:.1} E0.4 F1800\n"));
            }
            s.push_str("G1 E-2 F2400 ; retract\n");
        }
        s.push_str("; filament used [g] = 4.66\n");
        s.push_str("; estimated printing time (normal mode) = 1h 4m 12s\n");
        s
    }

    #[test]
    fn a_sliced_square_parses_into_layers_of_four_walls() {
        let path = parse(&sample());
        assert_eq!(path.layer_count(), 3, "three z values");
        assert_eq!(path.extrusions.len(), 12, "four walls on each layer");
        assert_eq!(path.layer_z[0], 0.2);
        assert!((path.layer_height_mm().expect("height") - 0.2).abs() < 1e-5);
        let (lo, hi) = path.bounds().expect("bounds");
        assert_eq!(lo[0], 10.0);
        assert_eq!(hi[0], 20.0);
        assert_eq!(hi[2], 0.6);
        // Each layer's four walls are its own.
        for layer in 0..3u32 {
            assert_eq!(
                path.extrusions.iter().filter(|e| e.layer == layer).count(),
                4
            );
        }
    }

    /// The travel to the start of each wall and the retraction between layers
    /// are moves with no filament coming out, and neither may be drawn.
    #[test]
    fn travels_and_retractions_are_not_extrusions() {
        let path = parse(&sample());
        // The travel goes to (10, 10); nothing is drawn arriving there, so no
        // extrusion may *start* anywhere but on the square.
        for e in &path.extrusions {
            assert!(e.a[0] >= 10.0 && e.a[0] <= 20.0, "{:?}", e.a);
            assert!(e.b[0] >= 10.0 && e.b[0] <= 20.0, "{:?}", e.b);
        }
        // A file that is only travels draws nothing at all.
        let travels = parse("G90\nM83\nG1 X10 Y10 F9000\nG1 X50 Y50 F9000\n");
        assert!(travels.extrusions.is_empty());
    }

    /// Absolute extrusion is the other dialect, and the same square in it has
    /// to come out the same shape — including across the `G92 E0` a slicer
    /// writes at every layer, which a parser that missed it would read as one
    /// enormous retraction.
    #[test]
    fn absolute_extrusion_and_g92_read_the_same_square() {
        let mut s = String::from("G90\nM82\nG1 Z0.2\nG1 X10 Y10 F9000\n");
        let mut e = 0.0;
        for (x, y) in [(20.0, 10.0), (20.0, 20.0)] {
            e += 0.4;
            s.push_str(&format!("G1 X{x:.1} Y{y:.1} E{e:.2}\n"));
        }
        // The layer's `G92 E0` — a slicer writing absolute extrusion resets the
        // counter constantly, and a parser that missed it would read the next
        // move as an enormous retraction.
        s.push_str("G92 E0\n");
        e = 0.0;
        for (x, y) in [(10.0, 20.0), (10.0, 10.0)] {
            e += 0.4;
            s.push_str(&format!("G1 X{x:.1} Y{y:.1} E{e:.2}\n"));
        }
        let path = parse(&s);
        assert_eq!(path.extrusions.len(), 4);
        assert_eq!(path.layer_count(), 1);
    }

    /// Relative *positioning* is the third dialect, and inches are the fourth.
    #[test]
    fn relative_moves_and_inches_land_in_millimeters() {
        let path = parse("M83\nG91\nG1 X10 E1\nG1 Y10 E1\n");
        let (lo, hi) = path.bounds().expect("bounds");
        assert_eq!(lo, [0.0, 0.0, 0.0]);
        assert_eq!(hi, [10.0, 10.0, 0.0]);

        let inches = parse("M83\nG20\nG90\nG1 X1 E1\n");
        let (_, hi) = inches.bounds().expect("bounds");
        assert!((hi[0] - 25.4).abs() < 1e-3, "{hi:?}");
    }

    /// Both comment dialects, since §6 M14 names both by hand.
    #[test]
    fn the_slicers_comments_are_read_in_both_spellings() {
        let prusa = parse(&sample());
        assert_eq!(prusa.facts.filament_g, Some(4.66));
        assert_eq!(prusa.facts.print_time.as_deref(), Some("1h 4m 12s"));
        assert_eq!(prusa.facts.layer_height_mm, Some(0.2));
        assert!(prusa
            .facts
            .slicer
            .as_deref()
            .is_some_and(|s| s.starts_with("PrusaSlicer")));
        assert_eq!(prusa.facts.filament_field().as_deref(), Some("4.7 g"));

        let orca = parse(concat!(
            "; generated by OrcaSlicer 1.9.0\n",
            "; filament used [g] : 12.3\n",
            "; model printing time: 41m 8s\n",
            "M83\nG1 X1 E1\n"
        ));
        assert_eq!(orca.facts.filament_g, Some(12.3));
        assert_eq!(orca.facts.print_time.as_deref(), Some("41m 8s"));
        assert_eq!(orca.facts.slicer.as_deref(), Some("OrcaSlicer 1.9.0"));

        // **Orca's real line carries two figures**, and the quotation is the
        // first of them — found by putting a realistic header in front of the
        // parser (`zd-orca-3l.gcode`), where the whole line came through and
        // pushed everything else off the info bar.
        let both = parse(concat!(
            "; model printing time: 3m 20s; total estimated time: 5m 51s\n",
            "M83\nG1 X1 E1\n"
        ));
        assert_eq!(both.facts.print_time.as_deref(), Some("3m 20s"));
        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/zd-orca-3l.gcode");
        let zd = load(&fixture).expect("the fixture parses");
        assert_eq!(zd.facts.print_time.as_deref(), Some("3m 20s"));
        assert_eq!(zd.facts.filament_g, Some(1.42));
        assert_eq!(zd.layer_count(), 3);
        assert_eq!(zd.facts.layer_height_mm, Some(0.2));
        assert!(zd
            .facts
            .slicer
            .as_deref()
            .is_some_and(|s| s.starts_with("OrcaSlicer")));
    }

    /// The extension proposes and the content decides: a `.gcode` full of prose
    /// is not a toolpath, and a toolpath under another name is not claimed.
    #[test]
    fn the_sniff_needs_both_the_name_and_a_command() {
        let sample = sample();
        assert!(sniff(sample.as_bytes(), Path::new("part.gcode")));
        assert!(sniff(sample.as_bytes(), Path::new("part.GCO")));
        assert!(sniff(sample.as_bytes(), Path::new("part.g")));
        assert!(!sniff(sample.as_bytes(), Path::new("part.txt")));
        assert!(!sniff(
            b"Good code is its own documentation.\nGenerally.\n",
            Path::new("notes.gcode")
        ));
        // A header of nothing but comments still sniffs, because the check
        // reads past them.
        let mut commented = String::new();
        for i in 0..200 {
            commented.push_str(&format!("; setting_{i} = {i}\n"));
        }
        commented.push_str("G1 X1 E1\n");
        assert!(sniff(commented.as_bytes(), Path::new("part.gcode")));
    }

    /// A file with moves but nothing extruded is refused in words rather than
    /// opened as an empty picture.
    #[test]
    fn a_toolpath_with_nothing_extruded_is_refused() {
        let dir = std::env::temp_dir().join(format!("dlv-gcode-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("empty.gcode");
        std::fs::write(&path, "G90\nG1 X10 Y10 F9000\n").expect("write");
        let err = load(&path).expect_err("refused");
        assert!(matches!(err, DocError::Refused(_)), "{err:?}");
        let _ = std::fs::remove_file(&path);
    }

    /// The fixture in the tree (§8) — the same shape a slicer writes, in the
    /// *other* dialect from `sample()`'s: absolute extrusion with retractions,
    /// which is what makes it worth having a second one.
    #[test]
    fn the_fixture_slices_into_twenty_four_layers_of_a_twenty_millimeter_box() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/zc-print-24l.gcode");
        let toolpath = load(&path).expect("the fixture parses");
        assert_eq!(toolpath.layer_count(), 24);
        // Two walls of four sides plus one infill diagonal, on every layer.
        assert_eq!(toolpath.extrusions.len(), 24 * 9);
        assert_eq!(toolpath.layer_height_mm(), Some(0.5));
        let (lo, hi) = toolpath.bounds().expect("bounds");
        assert_eq!((lo[0], hi[0]), (10.0, 30.0));
        assert!((hi[2] - 12.0).abs() < 1e-4, "{hi:?}");
        assert_eq!(toolpath.facts.filament_g, Some(9.88));
        assert_eq!(toolpath.facts.print_time.as_deref(), Some("22m 41s"));
        // The retractions between the walls are travels, so no extrusion may
        // jump from one wall to the next.
        for e in &toolpath.extrusions {
            assert_eq!(e.a[2], e.b[2], "an extrusion never changes layer");
        }
    }

    /// The layer height a *variable* print measures is the median gap, not the
    /// mean: one thick first layer must not move the number.
    #[test]
    fn the_measured_layer_height_is_the_median_gap() {
        let mut s = String::from("M83\nG90\n");
        for z in [0.3f64, 0.5, 0.7, 0.9] {
            s.push_str(&format!("G1 Z{z}\nG1 X10 E1\nG1 X0 E1\n"));
        }
        let path = parse(&s);
        assert_eq!(path.layer_count(), 4);
        assert!((path.measured_layer_height().expect("height") - 0.2).abs() < 1e-5);
    }

    /// **The clock is the file's feed rates** (the review's third item), and it
    /// is arithmetic anybody can check: 20 mm at `F1200` (20 mm/s) is one
    /// second, and the same 20 mm at `F2400` is half of one.
    #[test]
    fn a_move_takes_its_own_length_over_its_own_feed() {
        let path = parse(
            "M83\nG90\n\
             G1 Z0.2\n\
             G1 X0 Y0\n\
             G1 X20 Y0 E1 F1200\n\
             G1 X20 Y20 E1 F2400\n\
             G1 X0 Y20 E1\n",
        );
        assert_eq!(path.extrusions.len(), 3);
        assert_eq!(path.extrusions[0].feed_mm_s, 20.0);
        // Modal: the third move never said a feed and runs at the second's.
        assert_eq!(path.extrusions[2].feed_mm_s, 40.0);
        assert_eq!(path.extrusions[0].duration_us(), 1_000_000);
        assert_eq!(path.extrusions[1].duration_us(), 500_000);
        assert_eq!(path.ends_us, vec![1_000_000, 1_500_000, 2_000_000]);
        assert_eq!(path.total_us(), 2_000_000);

        // Where the nozzle is: finished moves, and how far through the one in
        // flight — which is what draws the segment being laid down.
        assert_eq!(path.at_us(0), (0, 0.0));
        assert_eq!(path.at_us(500_000), (0, 0.5));
        assert_eq!(path.at_us(1_000_000), (1, 0.0));
        assert_eq!(path.at_us(1_250_000), (1, 0.5));
        // At the end everything is drawn and nothing is in flight.
        assert_eq!(path.at_us(2_000_000), (3, 0.0));
        assert_eq!(path.at_us(9_999_999), (3, 0.0));
        // Before the start, and on a file with no clock at all.
        assert_eq!(path.at_us(-5), (0, 0.0));
        assert_eq!(Toolpath::default().at_us(10), (0, 0.0));
        assert_eq!(Toolpath::default().total_us(), 0);

        // An `F0` is a real thing to find in a file and is not an eternity.
        let stalled = parse("M83\nG90\nG1 Z0.2\nG1 X0 Y0\nG1 X20 Y0 E1 F0\n");
        assert!(stalled.total_us() > 0 && stalled.total_us() < 60_000_000);
    }

    /// The layer axis of the clock — what `PgUp`/`PgDn` land on and what the
    /// timeline lane draws its boundaries at.
    #[test]
    fn every_layer_has_a_time_it_starts_at() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/zc-print-24l.gcode");
        let toolpath = load(&path).expect("the fixture parses");
        assert_eq!(toolpath.layer_count(), 24);
        assert!(toolpath.total_us() > 0);

        // The first layer starts at zero and every one after it starts later.
        assert_eq!(toolpath.layer_start_us(0), Some(0));
        let starts: Vec<i64> = (0..24)
            .map(|l| {
                toolpath
                    .layer_start_us(l)
                    .expect("a layer with moves on it")
            })
            .collect();
        for pair in starts.windows(2) {
            assert!(pair[1] > pair[0], "{pair:?}");
        }
        assert!(*starts.last().expect("24 layers") < toolpath.total_us());
        assert_eq!(toolpath.layer_start_us(24), None);

        // …and the reverse lookup agrees with it at both edges of a layer.
        assert_eq!(toolpath.layer_at_us(0), 0);
        assert_eq!(toolpath.layer_at_us(starts[5]), 5);
        assert_eq!(toolpath.layer_at_us(starts[5] - 1), 4);
        assert_eq!(toolpath.layer_at_us(toolpath.total_us()), 23);

        // The lane's ticks: one per layer, ascending, inside the track.
        let ticks = toolpath.layer_fractions();
        assert_eq!(ticks.len(), 24);
        assert_eq!(ticks[0], 0.0);
        for pair in ticks.windows(2) {
            assert!(pair[1] > pair[0] && pair[1] < 1.0, "{pair:?}");
        }

        // **The clock and the quotation are two different things, and stay
        // two.** The measured total here is 216 walls of 20 mm at 30 mm/s —
        // 2.4 minutes, arithmetic anybody can check — while the file's header
        // says "22m 41s", which on this hand-written fixture is a number
        // somebody made up. On a real slicer's file the gap is smaller and in
        // the same direction: this clock has no travels, no acceleration and no
        // fan pauses in it. Neither number is ever adjusted towards the other.
        assert_eq!(toolpath.facts.print_time.as_deref(), Some("22m 41s"));
        let minutes = toolpath.total_us() as f64 / 60_000_000.0;
        assert!((2.3..2.5).contains(&minutes), "{minutes} minutes");
    }

    /// **Where a layer begins is looked up, not searched for** (2026-08-08's
    /// orbit fix). `layer_first` has to agree with the walk it replaced —
    /// including on a file that comes *back down* to a layer it has already
    /// printed, where "where does layer 1 begin" means the first time and not
    /// the second.
    #[test]
    fn a_layers_first_move_is_remembered_at_parse_and_not_hunted_for() {
        // Up to the third layer and back down to the second: a sequential
        // print, or a file with an ironing pass on it.
        let path = parse(
            "M83\nG90\n             G1 Z0.2\nG1 X0 Y0\nG1 X20 Y0 E1 F1200\n             G1 Z0.4\nG1 X0 Y0\nG1 X20 Y0 E1 F1200\n             G1 Z0.6\nG1 X0 Y0\nG1 X20 Y0 E1 F1200\n             G1 Z0.4\nG1 X0 Y0\nG1 X20 Y20 E1 F1200\n",
        );
        assert_eq!(path.layer_count(), 3);
        assert_eq!(path.extrusions.len(), 4);
        assert_eq!(path.layer_first, vec![0, 1, 2], "the *first* time on each");
        // The array is exactly the walk it replaced, layer by layer.
        for l in 0..path.layer_count() {
            let scanned = path
                .extrusions
                .iter()
                .position(|e| e.layer as usize == l)
                .map(|i| path.start_us(i));
            assert_eq!(path.layer_start_us(l), scanned, "layer {l}");
        }
        assert_eq!(path.layer_start_us(3), None, "past the last layer");
        assert_eq!(Toolpath::default().layer_start_us(0), None);
    }

    /// …and it is what makes the timeline lane affordable. The lane asks for
    /// **every** layer's start on **every** frame, and the walk it replaced was
    /// `layers × extrusions` — 65 ms a frame on a file this size, which is an
    /// orbit at fifteen frames a second. The bound is deliberately loose (a
    /// hundredth of the old cost is still fifty times the new one): what it
    /// guards against is somebody putting the linear search back, not a
    /// millisecond of drift.
    #[test]
    fn asking_for_every_layers_start_is_cheap_enough_to_do_every_frame() {
        let mut text = String::from("M83\nG90\nG21\n");
        for layer in 0..400 {
            text.push_str(&format!("G1 Z{:.2}\n", 0.2 * (layer + 1) as f64));
            for i in 0..100 {
                text.push_str(&format!("G1 X{i} Y0 E0.1 F1800\n"));
            }
        }
        let path = parse(&text);
        assert_eq!(path.layer_count(), 400);
        assert!(path.extrusions.len() > 39_000);
        let t0 = std::time::Instant::now();
        for _ in 0..60 {
            assert_eq!(path.layer_fractions().len(), 400);
        }
        let per_frame = t0.elapsed().as_secs_f32() / 60.0 * 1000.0;
        assert!(per_frame < 2.0, "{per_frame:.2} ms a frame");
    }
}
