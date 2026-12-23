//! The blank state: what a `delightviewer` with no file in it shows.
//!
//! It exists for two moments — a bare `delightviewer` typed by hand, and the
//! last file in a folder trashed out from under the viewer — and both of them
//! want the same thing, which is *a way forward*, not an apology. So the panel
//! is a mark, a sentence, and three buttons, each one carrying the key that
//! does the same thing: the empty state is where a keyboard-native app either
//! teaches its keys or loses the argument (`delightful-ui` on empty states —
//! an empty state is an invitation).
//!
//! Painted, like every other overlay here, rather than built out of widgets:
//! there is no toolkit in this app and the chrome is all `Painter` calls.

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Rect, Stroke, StrokeKind, Vec2};

use super::hover::{pressed_rect, Hovers};
use super::{key_font, mix, text_width, text_width_in, ACCENT, CARD_EDGE, TEXT, TEXT_DIM};

/// A control on the blank panel. The `Hovers` key, so each one fades on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlankHit {
    Open,
    Help,
    Quit,
}

/// Where the buttons landed, for hit-testing a click.
#[derive(Debug, Clone, Copy)]
pub struct Hits {
    pub open: Rect,
    pub help: Rect,
    pub quit: Rect,
}

impl Hits {
    pub fn at(&self, pos: egui::Pos2) -> Option<BlankHit> {
        // Generously, and in the order they are drawn: these are the only
        // targets on the window, so a near miss should still land.
        let pad = Vec2::splat(2.0);
        if self.open.expand2(pad).contains(pos) {
            return Some(BlankHit::Open);
        }
        if self.help.expand2(pad).contains(pos) {
            return Some(BlankHit::Help);
        }
        if self.quit.expand2(pad).contains(pos) {
            return Some(BlankHit::Quit);
        }
        None
    }
}

const TITLE_SIZE: f32 = 21.0;
const SUB_SIZE: f32 = 13.0;
const BUTTON_H: f32 = 34.0;
const KEY_SIZE: f32 = 11.0;

/// Draw the whole panel, centred in `area`, and hand back where its buttons
/// went.
pub fn draw(painter: &Painter, area: Rect, hovers: &Hovers<BlankHit>) -> Hits {
    // The block is laid out around its own centre, lifted a little above the
    // window's: an optically centred column sits above the geometric middle,
    // and the secondary row hangs below without dragging the eye down.
    let centre = egui::pos2(area.center().x, area.center().y - 26.0);

    mark(painter, egui::pos2(centre.x, centre.y - 74.0));

    painter.text(
        egui::pos2(centre.x, centre.y + 14.0),
        Align2::CENTER_CENTER,
        "delightviewer",
        FontId::proportional(TITLE_SIZE),
        TEXT,
    );
    painter.text(
        egui::pos2(centre.x, centre.y + 40.0),
        Align2::CENTER_CENTER,
        "Nothing open — pick something to look at",
        FontId::proportional(SUB_SIZE),
        TEXT_DIM,
    );

    // The primary action, on its own, wide enough to be the obvious thing.
    let open = Rect::from_center_size(
        egui::pos2(centre.x, centre.y + 82.0),
        Vec2::new(200.0, BUTTON_H),
    );
    button(
        painter,
        open,
        "Open a file",
        "o",
        true,
        hovers,
        BlankHit::Open,
    );

    // The two that are not the point, side by side under it.
    let secondary = [
        (BlankHit::Help, "Keymap", "?"),
        (BlankHit::Quit, "Quit", "q"),
    ];
    let widths: Vec<f32> = secondary
        .iter()
        .map(|(_, label, key)| secondary_width(painter, label, key))
        .collect();
    let gap = 10.0;
    let total: f32 = widths.iter().sum::<f32>() + gap * (secondary.len() - 1) as f32;
    let mut x = centre.x - total / 2.0;
    let mut rects = Vec::with_capacity(secondary.len());
    for ((hit, label, key), w) in secondary.iter().zip(&widths) {
        let r = Rect::from_min_size(
            egui::pos2(x, centre.y + 82.0 + BUTTON_H / 2.0 + 12.0),
            Vec2::new(*w, 28.0),
        );
        button(painter, r, label, key, false, hovers, *hit);
        rects.push(r);
        x += w + gap;
    }

    // The command line, said once, in the font it is typed in. It belongs to
    // the block rather than to the window, so a tall window does not leave it
    // stranded on its own at the bottom — but it will not ride up over the
    // buttons in a short one either.
    let hint_y = (centre.y + 172.0).min(area.bottom() - 22.0);
    painter.text(
        egui::pos2(centre.x, hint_y),
        Align2::CENTER_CENTER,
        "delightviewer <file>",
        key_font(10.5),
        Color32::from_rgb(86, 95, 137),
    );

    Hits {
        open,
        help: rects[0],
        quit: rects[1],
    }
}

/// The mark: three cards fanned like a stack of things you could be looking
/// at, the front one bearing a play triangle.
///
/// Geometry rather than an icon, for the reason the rest of the chrome is
/// geometry — there is no asset pipeline here, and a shape built from the same
/// rounding and the same two greys as every card in the app belongs to it in a
/// way a bitmap never would.
fn mark(painter: &Painter, at: egui::Pos2) {
    let card = Vec2::new(88.0, 62.0);
    // Back to front, so the front one is drawn over the two behind it. Each is
    // a step smaller in alpha and a step further out — one gesture, not three
    // shapes.
    for (dx, dy, rot, fill, edge) in [
        (-26.0f32, -9.0f32, -0.16f32, 21u8, 42u8),
        (18.0, -4.0, 0.11, 26, 50),
        (0.0, 8.0, 0.0, 34, 66),
    ] {
        let rect = Rect::from_center_size(at + Vec2::new(dx, dy), card);
        // egui's painter has no rotation for a rect, so the fanned ones are
        // drawn as a rotated quad and only the upright front card gets the
        // rounded-rect treatment. At this size the difference is a couple of
        // pixels of corner on shapes that are 22 % opaque anyway.
        if rot == 0.0 {
            painter.rect_filled(rect, CornerRadius::same(8), dusk(fill));
            painter.rect_stroke(
                rect,
                CornerRadius::same(8),
                Stroke::new(1.0, dusk(edge)),
                StrokeKind::Inside,
            );
        } else {
            let (s, c) = rot.sin_cos();
            let centre = rect.center();
            let corners: Vec<egui::Pos2> = [
                (-card.x / 2.0, -card.y / 2.0),
                (card.x / 2.0, -card.y / 2.0),
                (card.x / 2.0, card.y / 2.0),
                (-card.x / 2.0, card.y / 2.0),
            ]
            .into_iter()
            .map(|(x, y)| centre + Vec2::new(x * c - y * s, x * s + y * c))
            .collect();
            painter.add(egui::Shape::convex_polygon(
                corners,
                dusk(fill),
                Stroke::new(1.0, dusk(edge)),
            ));
        }
    }
    // The play triangle on the front card — the one accent on the whole panel
    // that is not a button, and the thing that says "media" rather than
    // "document".
    let c = at + Vec2::new(0.0, 8.0);
    painter.add(egui::Shape::convex_polygon(
        vec![
            c + Vec2::new(-6.0, -8.5),
            c + Vec2::new(9.5, 0.0),
            c + Vec2::new(-6.0, 8.5),
        ],
        Color32::from_rgba_unmultiplied(ACCENT.r(), ACCENT.g(), ACCENT.b(), 190),
        Stroke::NONE,
    ));
}

fn secondary_width(painter: &Painter, label: &str, key: &str) -> f32 {
    text_width(painter, label, SUB_SIZE) + key_width(painter, key) + 30.0
}

fn key_width(painter: &Painter, key: &str) -> f32 {
    (text_width_in(painter, key, key_font(KEY_SIZE)) + 12.0).max(20.0)
}

/// One button: label, then the key that does the same thing.
///
/// Hover is instant in and faded out, and the press squeezes the rectangle —
/// the same two rules the toolbar follows (`ui::hover`), because a button on
/// the blank state is not a different kind of button.
fn button(
    painter: &Painter,
    rect: Rect,
    label: &str,
    key: &str,
    primary: bool,
    hovers: &Hovers<BlankHit>,
    hit: BlankHit,
) {
    let hover = hovers.hover(hit);
    let press = hovers.press(hit);
    let rect = pressed_rect(rect, press);
    let rounding = CornerRadius::same(if primary { 10 } else { 8 });

    let (base_fill, hot_fill) = match primary {
        true => (
            Color32::from_rgba_unmultiplied(ACCENT.r(), ACCENT.g(), ACCENT.b(), 26),
            Color32::from_rgba_unmultiplied(ACCENT.r(), ACCENT.g(), ACCENT.b(), 54),
        ),
        false => (
            Color32::from_rgba_unmultiplied(255, 255, 255, 8),
            Color32::from_rgba_unmultiplied(255, 255, 255, 20),
        ),
    };
    painter.rect_filled(rect, rounding, lerp_rgba(base_fill, hot_fill, hover));
    let edge = if primary {
        mix(
            Color32::from_rgba_unmultiplied(ACCENT.r(), ACCENT.g(), ACCENT.b(), 150),
            ACCENT,
            hover,
        )
    } else {
        mix(CARD_EDGE, Color32::from_rgb(86, 95, 137), hover)
    };
    hovers.ripple(painter, hit, rect, rounding);
    painter.rect_stroke(rect, rounding, Stroke::new(1.0, edge), StrokeKind::Inside);

    // Label and key sit as one group, centred together, so the pair reads as
    // "this button, and this is its key" rather than as two things.
    let size = if primary { SUB_SIZE + 1.0 } else { SUB_SIZE };
    let label_w = text_width(painter, label, size);
    let kw = key_width(painter, key);
    let group = label_w + 10.0 + kw;
    let left = rect.center().x - group / 2.0;
    let colour = if primary {
        mix(TEXT, Color32::WHITE, hover)
    } else {
        mix(TEXT_DIM, TEXT, hover)
    };
    painter.text(
        egui::pos2(left, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(size),
        colour,
    );
    let cap = Rect::from_center_size(
        egui::pos2(left + label_w + 10.0 + kw / 2.0, rect.center().y),
        Vec2::new(kw, 19.0),
    );
    painter.rect_filled(cap, CornerRadius::same(5), Color32::from_rgb(31, 35, 53));
    painter.rect_stroke(
        cap,
        CornerRadius::same(5),
        Stroke::new(1.0, mix(CARD_EDGE, Color32::from_rgb(86, 95, 137), hover)),
        StrokeKind::Inside,
    );
    painter.text(
        cap.center(),
        Align2::CENTER_CENTER,
        key,
        key_font(KEY_SIZE),
        colour,
    );
}

/// `ui::mix` keeps the first colour's alpha, which is exactly wrong for the
/// button fills — the whole difference between resting and hot is the alpha.
fn lerp_rgba(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_unmultiplied(
        l(a.r(), b.r()),
        l(a.g(), b.g()),
        l(a.b(), b.b()),
        l(a.a(), b.a()),
    )
}

/// A grey of the window's own blue, `v` being its red and green.
fn dusk(v: u8) -> Color32 {
    Color32::from_rgb(v, v, (v as f32 * 1.4) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The panel's three buttons have to be somewhere a pointer can reach:
    /// inside the window, not overlapping, and each hit-testing to itself.
    #[test]
    fn the_blank_panel_lays_its_buttons_out_where_they_can_be_clicked() {
        let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0));
        let hovers: Hovers<BlankHit> = Hovers::new();
        let ctx = egui::Context::default();
        let mut hits = None;
        let _ = ctx.run_ui(Default::default(), |ui| {
            hits = Some(draw(ui.painter(), area, &hovers));
        });
        let hits = hits.expect("drawn");
        for r in [hits.open, hits.help, hits.quit] {
            assert!(area.contains_rect(r), "{r:?} is off the window");
        }
        assert!(!hits.help.intersects(hits.quit));
        assert!(hits.open.bottom() <= hits.help.top());
        assert_eq!(hits.at(hits.open.center()), Some(BlankHit::Open));
        assert_eq!(hits.at(hits.help.center()), Some(BlankHit::Help));
        assert_eq!(hits.at(hits.quit.center()), Some(BlankHit::Quit));
        assert_eq!(hits.at(egui::pos2(4.0, 4.0)), None);
        // The pair is centred under the primary button, not shoved to one side.
        let pair = (hits.help.left() + hits.quit.right()) / 2.0;
        assert!((pair - hits.open.center().x).abs() < 1.0, "{pair}");
    }

    /// A small window is the one that breaks a hand-laid-out panel, and the
    /// viewer is resizable.
    #[test]
    fn the_panel_still_fits_a_small_window() {
        let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(420.0, 320.0));
        let hovers: Hovers<BlankHit> = Hovers::new();
        let ctx = egui::Context::default();
        let mut hits = None;
        let _ = ctx.run_ui(Default::default(), |ui| {
            hits = Some(draw(ui.painter(), area, &hovers));
        });
        let hits = hits.expect("drawn");
        for r in [hits.open, hits.help, hits.quit] {
            assert!(r.left() > area.left() && r.right() < area.right(), "{r:?}");
        }
    }
}
