//! The adopt-a-signature modal (§6 M9), and the one function that draws a
//! signature small.
//!
//! **Two ways in, one card.** A signature is either **drawn** — with a pointer,
//! on a wide canvas with a faint baseline, which is what a trackpad or a stylus
//! is for — or **typed**, a name set in the vendored handwriting face. They are
//! the same act with different hands, so they are two tabs of one card rather
//! than two cards: what comes out of either is a `Signature`, and the tab pair
//! is the same control the Save-as card wears for the same reason.
//!
//! **Adopting is a decision, not a setting.** The card has one verb — *Adopt* —
//! and what it does is write a small file into the data directory that will
//! still be there in a year. That is why it asks rather than simply arming the
//! tool with whatever was last drawn: a signature is a thing you make once and
//! reach for a hundred times, and a modal is the honest shape for the once.

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Pos2, Rect, Stroke, StrokeKind, Vec2};

use dlv_doc::edit::Point;
use dlv_doc::signature::{Ink, Signature};

use super::hover::{pressed_rect, Hovers};
use super::{mix, ACCENT, CARD_EDGE, CARD_PADDING, DANGER, TEXT, TEXT_DIM};

const WIDTH: f32 = 420.0;
const PAD: f32 = CARD_PADDING + 4.0;
const TITLE_SIZE: f32 = 16.0;
const TITLE_LINE: f32 = 20.0;
const HEADER_GAP: f32 = 14.0;
const HEADER_H: f32 = TITLE_LINE + HEADER_GAP;
const CLOSE: f32 = TITLE_LINE;
const CLOSE_GRAB: f32 = 6.0;
/// How far past [`CLOSE`] the hover wash reaches — Save-as's `CLOSE_WASH`, for
/// the same reason and to the same number, so the two cards' close buttons
/// light up identically.
const CLOSE_WASH: f32 = 3.5;
const BTN_ROUNDING: u8 = 7;
const PANEL_ROUNDING: u8 = BTN_ROUNDING + PAD as u8;
const SEG_ROUNDING: u8 = 9;
const TABS_H: f32 = 30.0;
const ROW_GAP: f32 = 12.0;
/// The canvas: wide and short, because that is the shape a name is written in
/// and a square one invites a doodle.
const CANVAS_H: f32 = 132.0;
const FIELD_H: f32 = 30.0;
/// The typed tab's own preview, under the field — the whole reason the typed
/// half is worth having is that you can see it before you commit to it.
const PREVIEW_H: f32 = 92.0;
const LABEL_H: f32 = 17.0;
const WARN_H: f32 = 25.0;
const ACTION_GAP: f32 = 16.0;
const BTN_H: f32 = 34.0;
/// The gap between the two action buttons, and how much of the row the primary
/// one takes.
const BTN_GAP: f32 = 10.0;

const PLATE: Color32 = Color32::from_rgb(31, 35, 53);
const EDGE: Color32 = Color32::from_rgb(59, 66, 97);
/// The canvas's baseline: present enough to write on, quiet enough not to be
/// mistaken for part of the signature.
const BASELINE: Color32 = Color32::from_rgb(59, 66, 97);
/// The ink the pad draws with. Not the palette's — the palette is for marks
/// *about* a document, and this card is about the signature itself, which is
/// shown as ink on paper whatever color it is later placed in.
const INK: Color32 = Color32::from_rgb(232, 232, 238);

/// Where the baseline sits in the canvas, as a fraction of its height. Two
/// thirds down: descenders need somewhere to go.
const BASELINE_AT: f32 = 0.68;

/// Which half of the card is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Draw,
    Type,
}

/// What the pointer is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Close,
    Tab(Mode),
    Canvas,
    Name,
    Clear,
    Cancel,
    Adopt,
}

// The card borrows the toolbar strip's hover id space (`editbar::Hit::ExportRow`)
// exactly as the Save-as card does, so only one control in the whole chrome can
// ever be warm — one `Hovers` drives all of them.
const ID_BASE: usize = 200;

pub fn hover_id(target: Target) -> usize {
    ID_BASE
        + match target {
            Target::Close => 0,
            Target::Tab(Mode::Draw) => 1,
            Target::Tab(Mode::Type) => 2,
            Target::Canvas => 3,
            Target::Name => 4,
            Target::Clear => 5,
            Target::Cancel => 6,
            Target::Adopt => 7,
        }
}

/// The modal's state, while it is up.
pub struct Pad {
    pub mode: Mode,
    /// The strokes, in the canvas's **own** points — origin at its top-left, so
    /// nothing about them depends on where the card happened to be laid out.
    pub strokes: Vec<Vec<Point>>,
    /// True between the press and the release: the stroke at the end of
    /// `strokes` is still being written.
    pub drawing: bool,
    pub name: String,
    /// Set for one frame after the card opens on the typed tab, so the field
    /// takes egui's focus.
    pub field_fresh: bool,
    /// Said out loud above the buttons when Adopt has nothing to adopt.
    pub error: Option<String>,
}

impl Default for Pad {
    fn default() -> Pad {
        Pad::new()
    }
}

impl Pad {
    pub fn new() -> Pad {
        Pad {
            // Drawing is the one that makes a signature nobody else's, so it is
            // the one the card opens on.
            mode: Mode::Draw,
            strokes: Vec::new(),
            drawing: false,
            name: String::new(),
            field_fresh: false,
            error: None,
        }
    }

    pub fn set_mode(&mut self, mode: Mode) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.error = None;
        self.field_fresh = mode == Mode::Type;
    }

    /// While the name is being typed the card owns the keyboard whole: a
    /// signature is *words*, and `q` has to type a q rather than quit the
    /// viewer over an unfinished name.
    pub fn claims_keyboard(&self) -> bool {
        self.mode == Mode::Type
    }

    /// Start a stroke at `at`, in canvas points.
    pub fn press(&mut self, at: Point) {
        self.strokes.push(vec![at]);
        self.drawing = true;
        self.error = None;
    }

    /// Carry a stroke on. A sample nearer than a point to the last one is the
    /// pointer sitting still, not a stroke getting longer.
    pub fn draw_to(&mut self, at: Point) {
        if !self.drawing {
            return;
        }
        if let Some(stroke) = self.strokes.last_mut() {
            let far = stroke
                .last()
                .is_none_or(|p| (at.x - p.x).hypot(at.y - p.y) >= 1.0);
            if far {
                stroke.push(at);
            }
        }
    }

    pub fn release(&mut self) {
        self.drawing = false;
        // A press that never moved is a dot, and a dot is not a signature —
        // but it is also not an error, so it simply goes away.
        if self.strokes.last().is_some_and(|s| s.len() < 2) {
            self.strokes.pop();
        }
    }

    /// The `Clear` button, and what `0` means while the card is up.
    pub fn clear(&mut self) {
        self.strokes.clear();
        self.drawing = false;
        self.error = None;
    }

    pub fn has_ink(&self) -> bool {
        match self.mode {
            Mode::Draw => self.strokes.iter().any(|s| s.len() >= 2),
            Mode::Type => !self.name.trim().is_empty(),
        }
    }

    /// The signature this card would adopt, or the reason it would not.
    pub fn signature(&self) -> Result<Signature, String> {
        match self.mode {
            Mode::Draw => Signature::drawn(&today(), &self.strokes)
                .ok_or_else(|| "draw a signature first".to_string()),
            Mode::Type => {
                Signature::typed(&self.name).ok_or_else(|| "type a name first".to_string())
            }
        }
    }
}

/// Today, as `7 Aug 2026` — the label a **drawn** signature wears, because a
/// squiggle has no name of its own and "when I adopted it" is the only thing
/// anybody could tell two of them apart by.
///
/// The calendar is `dlv_doc::meta`'s — the info panel's own, which turns a
/// file's stat into a date the same way. A date library for one label would be
/// a dependency bigger than this whole milestone's data model, and a *second*
/// copy of the era arithmetic would be a wrong date waiting to happen.
fn today() -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, m, d) = dlv_doc::meta::civil_from_secs(secs);
    format!("{d} {} {y}", MONTHS[(m as usize).clamp(1, 12) - 1])
}

// ── Layout ─────────────────────────────────────────────────────────────────

pub struct Layout {
    pub panel: Rect,
    pub close: Rect,
    pub header_y: f32,
    /// The two tabs, in `Mode::Draw` then `Mode::Type` order.
    pub tabs: [Rect; 2],
    /// The drawing surface — only on the drawn tab.
    pub canvas: Option<Rect>,
    /// The name field and its preview — only on the typed one.
    pub name: Option<Rect>,
    pub preview: Option<Rect>,
    pub clear: Option<Rect>,
    pub warn: Pos2,
    pub cancel: Rect,
    pub adopt: Rect,
}

pub fn layout(area: Rect, pad: &Pad) -> Layout {
    let w = WIDTH - PAD * 2.0;
    let body = match pad.mode {
        Mode::Draw => LABEL_H + CANVAS_H + ROW_GAP,
        Mode::Type => LABEL_H + FIELD_H + ROW_GAP + LABEL_H + PREVIEW_H + ROW_GAP,
    };
    let warn_h = if pad.error.is_some() { WARN_H } else { 0.0 };
    let height = PAD * 2.0 + HEADER_H + TABS_H + ROW_GAP + body + ACTION_GAP + warn_h + BTN_H;
    let panel = Rect::from_center_size(area.center(), Vec2::new(WIDTH, height));
    let x = panel.left() + PAD;

    let close = Rect::from_min_size(
        egui::pos2(panel.right() - PAD - CLOSE, panel.top() + PAD),
        Vec2::splat(CLOSE),
    );
    let header_y = close.center().y;

    let mut y = panel.top() + PAD + HEADER_H;
    let strip = Rect::from_min_size(egui::pos2(x, y), Vec2::new(w, TABS_H));
    let half = w / 2.0;
    let tabs = [
        Rect::from_min_size(strip.min, Vec2::new(half, TABS_H)),
        Rect::from_min_size(
            egui::pos2(strip.left() + half, strip.top()),
            Vec2::new(w - half, TABS_H),
        ),
    ];
    y += TABS_H + ROW_GAP;

    let (mut canvas, mut name, mut preview, mut clear) = (None, None, None, None);
    match pad.mode {
        Mode::Draw => {
            let r = Rect::from_min_size(egui::pos2(x, y + LABEL_H), Vec2::new(w, CANVAS_H));
            // The Clear button lives on the label's own line, at the right —
            // it is about the canvas, so it sits on the canvas's caption rather
            // than beside the verb that ends the card.
            clear = Some(Rect::from_min_size(
                egui::pos2(x + w - 46.0, y),
                Vec2::new(46.0, LABEL_H),
            ));
            canvas = Some(r);
            y += LABEL_H + CANVAS_H + ROW_GAP;
        }
        Mode::Type => {
            name = Some(Rect::from_min_size(
                egui::pos2(x, y + LABEL_H),
                Vec2::new(w, FIELD_H),
            ));
            y += LABEL_H + FIELD_H + ROW_GAP;
            preview = Some(Rect::from_min_size(
                egui::pos2(x, y + LABEL_H),
                Vec2::new(w, PREVIEW_H),
            ));
            y += LABEL_H + PREVIEW_H + ROW_GAP;
        }
    }

    let warn = egui::pos2(x, y + ACTION_GAP - 6.0);
    let buttons = Rect::from_min_size(
        egui::pos2(x, panel.bottom() - PAD - BTN_H),
        Vec2::new(w, BTN_H),
    );
    // Cancel is the smaller of the two and sits on the left, where a secondary
    // verb goes; Adopt takes the rest.
    let cancel_w = (w - BTN_GAP) * 0.36;
    let cancel = Rect::from_min_size(buttons.min, Vec2::new(cancel_w, BTN_H));
    let adopt = Rect::from_min_size(
        egui::pos2(buttons.left() + cancel_w + BTN_GAP, buttons.top()),
        Vec2::new(w - cancel_w - BTN_GAP, BTN_H),
    );

    Layout {
        panel,
        close,
        header_y,
        tabs,
        canvas,
        name,
        preview,
        clear,
        warn,
        cancel,
        adopt,
    }
}

pub fn hit(area: Rect, pad: &Pad, pos: Pos2) -> Option<Target> {
    let l = layout(area, pad);
    if l.close.expand(CLOSE_GRAB).contains(pos) {
        return Some(Target::Close);
    }
    if l.tabs[0].contains(pos) {
        return Some(Target::Tab(Mode::Draw));
    }
    if l.tabs[1].contains(pos) {
        return Some(Target::Tab(Mode::Type));
    }
    if l.clear.is_some_and(|r| r.expand(4.0).contains(pos)) {
        return Some(Target::Clear);
    }
    if l.canvas.is_some_and(|r| r.contains(pos)) {
        return Some(Target::Canvas);
    }
    if l.name.is_some_and(|r| r.contains(pos)) {
        return Some(Target::Name);
    }
    if l.cancel.contains(pos) {
        return Some(Target::Cancel);
    }
    l.adopt.contains(pos).then_some(Target::Adopt)
}

pub fn covers(area: Rect, pad: &Pad, pos: Pos2) -> bool {
    layout(area, pad).panel.contains(pos)
}

// ── Drawing ────────────────────────────────────────────────────────────────

/// Draw the card. The name field is a real egui widget and is put into
/// [`Layout::name`] by the app straight after this returns.
pub fn draw(painter: &Painter, area: Rect, pad: &Pad, hovers: &Hovers) -> Layout {
    painter.rect_filled(area, 0, Color32::from_rgba_unmultiplied(0, 0, 0, 120));
    let l = layout(area, pad);
    painter.rect_filled(
        l.panel,
        CornerRadius::same(PANEL_ROUNDING),
        Color32::from_rgb(22, 22, 30),
    );
    painter.rect_filled(l.panel, CornerRadius::same(PANEL_ROUNDING), super::CARD_BG);

    painter.text(
        egui::pos2(l.panel.left() + PAD, l.header_y),
        Align2::LEFT_CENTER,
        "Adopt a signature",
        FontId::proportional(TITLE_SIZE),
        TEXT,
    );
    draw_close(painter, l.close, hovers);

    // The tab pair, in the Save-as card's own clothes: one outline round the
    // group, a filled selection, a hairline between.
    let strip = l.tabs[0].union(l.tabs[1]);
    painter.rect_filled(strip, CornerRadius::same(SEG_ROUNDING), PLATE);
    for (i, mode) in [Mode::Draw, Mode::Type].into_iter().enumerate() {
        let on = pad.mode == mode;
        let key = crate::ui::editbar::Hit::ExportRow(hover_id(Target::Tab(mode)));
        let (hover, press) = (hovers.hover(key), hovers.press(key));
        let r = pressed_rect(l.tabs[i].shrink(2.0), press);
        if on {
            painter.rect_filled(
                r,
                CornerRadius::same(5),
                Color32::from_rgba_unmultiplied(122, 162, 247, 44 + (26.0 * hover) as u8),
            );
        } else if hover > 0.0 {
            painter.rect_filled(
                r,
                CornerRadius::same(5),
                Color32::from_rgba_unmultiplied(255, 255, 255, (22.0 * hover) as u8),
            );
        }
        hovers.ripple(painter, key, r, 5);
        painter.text(
            r.center(),
            Align2::CENTER_CENTER,
            match mode {
                Mode::Draw => "Draw",
                Mode::Type => "Type",
            },
            FontId::proportional(13.0),
            if on { TEXT } else { mix(TEXT_DIM, TEXT, hover) },
        );
    }
    painter.rect_stroke(
        strip,
        CornerRadius::same(SEG_ROUNDING),
        Stroke::new(1.0, EDGE),
        StrokeKind::Inside,
    );

    if let Some(canvas) = l.canvas {
        label(painter, canvas, "Sign here");
        painter.rect_filled(canvas, CornerRadius::same(SEG_ROUNDING), PLATE);
        // The baseline: what turns a rectangle into somewhere to sign.
        let y = canvas.top() + canvas.height() * BASELINE_AT;
        painter.line_segment(
            [
                egui::pos2(canvas.left() + 16.0, y),
                egui::pos2(canvas.right() - 16.0, y),
            ],
            Stroke::new(1.0, BASELINE),
        );
        let nib = Stroke::new(2.2, INK);
        for stroke in &pad.strokes {
            painter.add(egui::Shape::line(
                stroke
                    .iter()
                    .map(|p| egui::pos2(canvas.left() + p.x, canvas.top() + p.y))
                    .collect(),
                nib,
            ));
        }
        painter.rect_stroke(
            canvas,
            CornerRadius::same(SEG_ROUNDING),
            Stroke::new(1.0, EDGE),
            StrokeKind::Inside,
        );
        if let Some(clear) = l.clear {
            let key = crate::ui::editbar::Hit::ExportRow(hover_id(Target::Clear));
            let warm = hovers.hover(key);
            painter.text(
                egui::pos2(clear.right(), clear.bottom() - 5.0),
                Align2::RIGHT_BOTTOM,
                "Clear",
                FontId::proportional(11.0),
                mix(TEXT_DIM, TEXT, warm),
            );
        }
    }

    if let Some(field) = l.name {
        label(painter, field, "Name");
        painter.rect_filled(field, CornerRadius::same(SEG_ROUNDING), PLATE);
        painter.rect_stroke(
            field,
            CornerRadius::same(SEG_ROUNDING),
            // **Always focused, so there is no hover ramp to draw.** The
            // Save-as card's name field warms EDGE → TEXT_DIM only while it is
            // *not* the focused stop and goes flat accent the moment it is;
            // this field has no unfocused state to warm out of, because the
            // typed tab has exactly one thing to do and the caret is already
            // in it.
            Stroke::new(1.0, ACCENT),
            StrokeKind::Inside,
        );
    }

    if let Some(box_) = l.preview {
        label(painter, box_, "Preview");
        painter.rect_filled(box_, CornerRadius::same(SEG_ROUNDING), PLATE);
        let name = pad.name.trim();
        if name.is_empty() {
            painter.text(
                box_.center(),
                Align2::CENTER_CENTER,
                "your name, in your hand",
                FontId::proportional(12.0),
                Color32::from_rgb(86, 95, 137),
            );
        } else {
            crate::edit::annotate::draw_hand(painter, name, box_.shrink(14.0), 0.0, INK);
        }
        painter.rect_stroke(
            box_,
            CornerRadius::same(SEG_ROUNDING),
            Stroke::new(1.0, EDGE),
            StrokeKind::Inside,
        );
    }

    if let Some(error) = &pad.error {
        painter.text(
            l.warn,
            Align2::LEFT_TOP,
            error,
            FontId::proportional(11.0),
            DANGER,
        );
    }

    button(painter, l.cancel, "Cancel", false, hovers, Target::Cancel);
    button(
        painter,
        l.adopt,
        "Adopt",
        pad.has_ink(),
        hovers,
        Target::Adopt,
    );

    painter.rect_stroke(
        l.panel,
        CornerRadius::same(PANEL_ROUNDING),
        Stroke::new(1.0, super::CARD_EDGE),
        StrokeKind::Inside,
    );
    l
}

fn label(painter: &Painter, ctrl: Rect, name: &str) {
    painter.text(
        egui::pos2(ctrl.left() + 1.0, ctrl.top() - 5.0),
        Align2::LEFT_BOTTOM,
        name,
        FontId::proportional(11.0),
        TEXT_DIM,
    );
}

fn button(
    painter: &Painter,
    rect: Rect,
    text: &str,
    primary: bool,
    hovers: &Hovers,
    target: Target,
) {
    let key = crate::ui::editbar::Hit::ExportRow(hover_id(target));
    let (hover, press) = (hovers.hover(key), hovers.press(key));
    let r = pressed_rect(rect, press);
    if primary {
        let dim = 0.82 + 0.18 * hover;
        painter.rect_filled(
            r,
            CornerRadius::same(BTN_ROUNDING),
            Color32::from_rgb(
                (ACCENT.r() as f32 * dim) as u8,
                (ACCENT.g() as f32 * dim) as u8,
                (ACCENT.b() as f32 * dim) as u8,
            ),
        );
    } else {
        painter.rect_filled(
            r,
            CornerRadius::same(BTN_ROUNDING),
            Color32::from_rgba_unmultiplied(255, 255, 255, 12 + (14.0 * hover) as u8),
        );
        painter.rect_stroke(
            r,
            CornerRadius::same(BTN_ROUNDING),
            Stroke::new(1.0, mix(EDGE, CARD_EDGE, hover)),
            StrokeKind::Inside,
        );
    }
    hovers.ripple(painter, key, r, BTN_ROUNDING);
    painter.text(
        r.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::proportional(13.0),
        if primary {
            Color32::from_rgb(22, 22, 30)
        } else {
            mix(TEXT_DIM, TEXT, hover)
        },
    );
}

fn draw_close(painter: &Painter, r: Rect, hovers: &Hovers) {
    let key = crate::ui::editbar::Hit::ExportRow(hover_id(Target::Close));
    let (hover, press) = (hovers.hover(key), hovers.press(key));
    let r = pressed_rect(r, press);
    if hover > 0.0 {
        // Wider than the glyph's own box, so the `×` sits in the wash rather
        // than wearing it — still inside `CLOSE_GRAB`, so nothing about the
        // target moves (see Save-as's `CLOSE_WASH`).
        painter.circle_filled(
            r.center(),
            r.width() / 2.0 + CLOSE_WASH,
            Color32::from_rgba_unmultiplied(255, 255, 255, (26.0 * hover) as u8),
        );
    }
    let wash = Rect::from_center_size(r.center(), Vec2::splat(r.width() + 2.0 * CLOSE_WASH));
    hovers.ripple(painter, key, wash, (wash.width() / 2.0) as u8);
    let ink = mix(TEXT_DIM, TEXT, hover);
    let c = r.center();
    let d = 4.5;
    for (dx, dy) in [(-d, -d), (-d, d)] {
        painter.line_segment(
            [
                egui::pos2(c.x + dx, c.y + dy),
                egui::pos2(c.x - dx, c.y - dy),
            ],
            Stroke::new(1.4, ink),
        );
    }
}

// ── One signature, drawn small ─────────────────────────────────────────────

/// Draw `sig` inside `box_`, keeping its own proportions and centered.
///
/// The one place a signature is drawn *as itself* rather than as a placed
/// annotation — the dropdown's rows and nothing else — which is why it lives
/// here and not in `annotate`.
pub fn preview(painter: &Painter, sig: &Signature, box_: Rect, ink: Color32) {
    let (w, h) = (box_.width().max(1.0), box_.height().max(1.0));
    let (fw, fh) = if w / h > sig.aspect {
        (h * sig.aspect, h)
    } else {
        (w, w / sig.aspect.max(1e-3))
    };
    let fitted = Rect::from_center_size(box_.center(), Vec2::new(fw, fh));
    match &sig.ink {
        Ink::Drawn(_) => {
            let unit = dlv_doc::edit::Rect {
                x0: fitted.left(),
                y0: fitted.top(),
                x1: fitted.right(),
                y1: fitted.bottom(),
            };
            let nib = Stroke::new(dlv_doc::signature::nib_width(unit).max(1.0), ink);
            for line in sig.ink.strokes_in(unit, 0.0) {
                painter.add(egui::Shape::line(
                    line.iter().map(|p| egui::pos2(p.x, p.y)).collect(),
                    nib,
                ));
            }
        }
        Ink::Typed { text, .. } => {
            crate::edit::annotate::draw_hand(painter, text, fitted, 0.0, ink)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> Rect {
        Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0))
    }

    /// Every control the card draws is hit at its own center, on both tabs,
    /// and the card fits inside the window it is centered in.
    #[test]
    fn every_control_is_hit_at_its_own_center() {
        for mode in [Mode::Draw, Mode::Type] {
            let mut pad = Pad::new();
            pad.set_mode(mode);
            let l = layout(area(), &pad);
            assert!(area().contains_rect(l.panel), "{mode:?}: the card escapes");
            assert_eq!(hit(area(), &pad, l.close.center()), Some(Target::Close));
            assert_eq!(
                hit(area(), &pad, l.tabs[0].center()),
                Some(Target::Tab(Mode::Draw))
            );
            assert_eq!(
                hit(area(), &pad, l.tabs[1].center()),
                Some(Target::Tab(Mode::Type))
            );
            assert_eq!(hit(area(), &pad, l.cancel.center()), Some(Target::Cancel));
            assert_eq!(hit(area(), &pad, l.adopt.center()), Some(Target::Adopt));
            assert!(!l.cancel.intersects(l.adopt), "the buttons share pixels");
            assert!(covers(area(), &pad, l.panel.center()));
            assert!(!covers(area(), &pad, egui::pos2(4.0, 4.0)));
            match mode {
                Mode::Draw => {
                    let canvas = l.canvas.expect("a canvas");
                    assert_eq!(hit(area(), &pad, canvas.center()), Some(Target::Canvas));
                    assert_eq!(
                        hit(area(), &pad, l.clear.expect("clear").center()),
                        Some(Target::Clear)
                    );
                    assert!(l.name.is_none() && l.preview.is_none());
                }
                Mode::Type => {
                    assert_eq!(
                        hit(area(), &pad, l.name.expect("a field").center()),
                        Some(Target::Name)
                    );
                    assert!(l.preview.is_some());
                    assert!(l.canvas.is_none() && l.clear.is_none());
                }
            }
        }
    }

    /// The pad is a stroke machine: a press starts one, a drag lengthens it, a
    /// release lands it, and a press that never moved leaves nothing behind.
    #[test]
    fn the_pad_records_strokes_and_drops_the_dots() {
        let mut pad = Pad::new();
        assert!(!pad.has_ink());
        assert!(pad.signature().is_err());

        pad.press(Point::new(10.0, 40.0));
        for x in 1..=20 {
            pad.draw_to(Point::new(10.0 + x as f32 * 4.0, 40.0 - x as f32));
        }
        pad.release();
        assert_eq!(pad.strokes.len(), 1);
        assert!(pad.has_ink());
        let sig = pad.signature().expect("a signature");
        assert!(sig.is_drawn());
        assert!(!sig.label.is_empty(), "a drawn signature wears its date");

        // A dot is not a stroke.
        pad.press(Point::new(80.0, 80.0));
        pad.release();
        assert_eq!(pad.strokes.len(), 1, "a click left a stroke behind");
        // …and a sample that has not moved is not a point.
        pad.press(Point::new(200.0, 20.0));
        pad.draw_to(Point::new(200.2, 20.1));
        assert_eq!(pad.strokes.last().map(|s| s.len()), Some(1));
        pad.draw_to(Point::new(220.0, 20.0));
        assert_eq!(pad.strokes.last().map(|s| s.len()), Some(2));
        pad.release();

        pad.clear();
        assert!(pad.strokes.is_empty() && !pad.has_ink());
    }

    /// The typed half: a name is a signature, whitespace is not, and switching
    /// tabs switches what Adopt would take.
    #[test]
    fn the_typed_tab_adopts_a_name() {
        let mut pad = Pad::new();
        pad.set_mode(Mode::Type);
        assert!(pad.claims_keyboard(), "a field of words wants the keyboard");
        assert!(pad.field_fresh);
        assert!(pad.signature().is_err());
        pad.name = "   ".into();
        assert!(!pad.has_ink());
        pad.name = "Brian Schwabauer".into();
        let sig = pad.signature().expect("a signature");
        assert!(!sig.is_drawn());
        assert_eq!(sig.label, "Brian Schwabauer");
        // Back to the drawn tab and the same card has nothing to adopt again.
        pad.set_mode(Mode::Draw);
        assert!(!pad.claims_keyboard());
        assert!(pad.signature().is_err());
    }

    /// The date on a drawn signature is a real date, not an epoch — through
    /// `dlv_doc::meta`'s calendar, which is the crate's only one.
    #[test]
    fn the_calendar_arithmetic_is_right() {
        let day = |days: i64| dlv_doc::meta::civil_from_secs(days * 86_400);
        assert_eq!(day(0), (1970, 1, 1));
        assert_eq!(day(-1), (1969, 12, 31));
        assert_eq!(day(59), (1970, 3, 1));
        // A leap day, and the day after it.
        assert_eq!(day(11_016), (2000, 2, 29));
        assert_eq!(day(11_017), (2000, 3, 1));
        // 2026-08-07 — the day this was written.
        assert_eq!(day(20_672), (2026, 8, 7));
        assert!(today().contains(char::is_numeric), "{}", today());
    }

    /// Both kinds of signature draw small without panicking, and a card with
    /// each tab up draws whole.
    #[test]
    fn the_card_and_the_previews_draw() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let drawn = Signature::drawn(
                "7 Aug 2026",
                &[vec![
                    Point::new(0.0, 10.0),
                    Point::new(10.0, 0.0),
                    Point::new(20.0, 10.0),
                ]],
            )
            .expect("drawn");
            let typed = Signature::typed("Brian").expect("typed");
            let box_ = Rect::from_min_size(egui::pos2(10.0, 10.0), Vec2::new(60.0, 20.0));
            for sig in [&drawn, &typed] {
                preview(ui.painter(), sig, box_, TEXT);
            }
            for mode in [Mode::Draw, Mode::Type] {
                let mut pad = Pad::new();
                pad.set_mode(mode);
                pad.name = "Brian".into();
                pad.error = Some("draw a signature first".into());
                draw(ui.painter(), area(), &pad, &Hovers::new());
            }
        });
    }
}
