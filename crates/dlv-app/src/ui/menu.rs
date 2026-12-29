//! The right-click context menu.
//!
//! **Why a viewer wants one.** Everything this app does is a keystroke, and
//! the help sheet (`?`) is the list of them — but a list of sixty is a
//! reference, not an offer. The context menu is the other half: the four or
//! five things worth doing *to the thing in front of you, right now*, at the
//! point of the pointer, with the key printed beside each one so the menu
//! teaches its own shortcuts and then stops being needed. That last part is
//! the whole design rule here — every row is a command out of [`Command`], and
//! the key it wears comes from the live keymap, so a rebind moves the menu too
//! and nothing here can describe a key the app does not have.
//!
//! **Context-aware, not exhaustive.** The rows are built by
//! `App::context_menu`: preview mode offers the view, the file and the way
//! into edit mode; edit mode offers the way out, the tools this document
//! actually has, and what can be done to the selection. A row that would do
//! nothing is not drawn grayed out — it is not there. A grayed row is a
//! promise you have to read to find out is empty.

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Pos2, Rect, Stroke, StrokeKind, Vec2};

use crate::command::Command;
use crate::keymap::Keymap;

use super::hover::{pressed_rect, Hovers};
use super::{card, key_font, mix, text_width, text_width_in, ACCENT, TEXT, TEXT_DIM};

const FONT: f32 = 12.5;
const ROW_H: f32 = 23.0;
/// A separator's own strip of air, rule included.
const RULE_H: f32 = 9.0;
/// Inside the plate, from its edge to a row.
const PAD: f32 = 5.0;
/// Inside a row, from its edge to the label.
const ROW_PAD: f32 = 10.0;
/// Between the longest label and the keys, so no key ever crowds a name.
const KEY_GAP: f32 = 26.0;
/// The tick in front of a row that is already on — the active tool.
const TICK: f32 = 12.0;
/// How far the menu keeps off the window edge when it has to be nudged back in.
const EDGE: f32 = 8.0;

/// One line of the menu.
pub enum Row {
    /// A command, under the name it goes by here — which can be more specific
    /// than the command's own title ("Leave edit mode" rather than "Edit
    /// mode"), because a menu row is read in place and a help list is not.
    Cmd(Command, String),
    /// A command that is currently *on*: the tool in hand, the panel that is
    /// up. Wears a tick.
    Active(Command, String),
    Separator,
}

impl Row {
    pub fn cmd(&self) -> Option<Command> {
        match self {
            Row::Cmd(c, _) | Row::Active(c, _) => Some(*c),
            Row::Separator => None,
        }
    }

    fn label(&self) -> &str {
        match self {
            Row::Cmd(_, l) | Row::Active(_, l) => l,
            Row::Separator => "",
        }
    }
}

/// An open menu.
pub struct Menu {
    /// Where the right-click landed. The menu hangs off this corner.
    pub at: Pos2,
    pub rows: Vec<Row>,
    /// The row the pointer is over, and the one the button went down on — the
    /// press/release pair every other control here uses, so a press that
    /// wanders off its row before release does nothing.
    pub hot: Option<usize>,
    pub pressed: Option<usize>,
    /// The rows' hover and press fades — the same "instant in, animated out"
    /// the toolbar's buttons wear (`ui::hover`), keyed by row index. A menu is
    /// built fresh every time it opens, so an index *is* a row's identity for
    /// as long as one exists.
    pub hovers: Hovers<usize>,
}

impl Menu {
    pub fn new(at: Pos2, rows: Vec<Row>) -> Menu {
        Menu {
            at,
            rows,
            hot: None,
            pressed: None,
            hovers: Hovers::new(),
        }
    }

    /// Advance the fades one frame. Called by the pointer pass, which runs
    /// every frame the menu is up.
    pub fn tick(&mut self, pointer: Option<Pos2>, now: std::time::Instant) {
        // The press only counts while the button is actually down on the row
        // it went down on — a press that wandered off is a press that is over.
        let held = self.pressed.filter(|p| Some(*p) == self.hot);
        self.hovers.tick(self.hot, held, pointer, now);
    }

    /// Is a fade still running? A menu that stopped being repainted would
    /// freeze a hover halfway out.
    ///
    /// Still *running* — an open menu with the pointer sitting on a row is a
    /// picture, not an animation, and it answers no here (`Hovers::animating`).
    /// A menu can be open for as long as somebody is deciding.
    pub fn animating(&self) -> bool {
        self.hovers.animating()
    }
}

/// Where every row landed.
pub struct Layout {
    pub plate: Rect,
    /// `(index into rows, its rect)` — separators excluded, since nothing can
    /// be done to one.
    pub rows: Vec<(usize, Rect)>,
}

/// Measure and place the menu. Kept apart from [`draw`] so the pointer can be
/// answered on the frame the menu opens, before anything has been painted.
pub fn layout(painter: &Painter, area: Rect, menu: &Menu, keymap: &Keymap) -> Layout {
    let mut widest_label: f32 = 0.0;
    let mut widest_key: f32 = 0.0;
    let mut height = PAD * 2.0;
    for row in &menu.rows {
        match row {
            Row::Separator => height += RULE_H,
            Row::Cmd(cmd, _) | Row::Active(cmd, _) => {
                height += ROW_H;
                widest_label = widest_label.max(text_width(painter, row.label(), FONT));
                if let Some(key) = keymap.binding_label(*cmd) {
                    widest_key = widest_key.max(text_width_in(painter, &key, key_font(FONT - 0.5)));
                }
            }
        }
    }
    let width = TICK + widest_label + KEY_GAP + widest_key + ROW_PAD * 2.0;
    // Off the corner the pointer is on, flipped back inside the window when
    // there is not room — a menu that opens half off screen is one you have to
    // move the mouse to read.
    let x = menu
        .at
        .x
        .min(area.right() - width - EDGE)
        .max(area.left() + EDGE);
    let y = menu
        .at
        .y
        .min(area.bottom() - height - EDGE)
        .max(area.top() + EDGE);
    let plate = Rect::from_min_size(egui::pos2(x, y), Vec2::new(width, height));

    let mut rows = Vec::new();
    let mut cursor = plate.top() + PAD;
    for (i, row) in menu.rows.iter().enumerate() {
        match row {
            Row::Separator => cursor += RULE_H,
            _ => {
                rows.push((
                    i,
                    Rect::from_min_size(
                        egui::pos2(plate.left() + PAD, cursor),
                        Vec2::new(plate.width() - PAD * 2.0, ROW_H),
                    ),
                ));
                cursor += ROW_H;
            }
        }
    }
    Layout { plate, rows }
}

/// The row under `pos`, if any.
pub fn hit(layout: &Layout, pos: Pos2) -> Option<usize> {
    layout
        .rows
        .iter()
        .find(|(_, r)| r.contains(pos))
        .map(|(i, _)| *i)
}

pub fn draw(painter: &Painter, area: Rect, menu: &Menu, keymap: &Keymap) {
    let layout = layout(painter, area, menu, keymap);
    card(painter, layout.plate);

    // The rules, drawn from where the rows are *not*: one between each pair of
    // consecutive row rects that has a separator between them in the list.
    let mut cursor = layout.plate.top() + PAD;
    for row in &menu.rows {
        match row {
            Row::Separator => {
                painter.line_segment(
                    [
                        egui::pos2(layout.plate.left() + PAD, cursor + RULE_H / 2.0),
                        egui::pos2(layout.plate.right() - PAD, cursor + RULE_H / 2.0),
                    ],
                    Stroke::new(1.0, Color32::from_rgb(47, 53, 73)),
                );
                cursor += RULE_H;
            }
            _ => cursor += ROW_H,
        }
    }

    for (i, r) in &layout.rows {
        let row = &menu.rows[*i];
        // Instant in, animated out (`delightful-ui` §3) — the same fades the
        // toolbar's buttons and the shape and save dropdowns wear, through the
        // same tracker, so a menu row and a toolbar button feel like one
        // control drawn twice rather than two controls that resemble each
        // other.
        let warm = menu.hovers.hover(*i);
        let press = menu.hovers.press(*i);
        let active = matches!(row, Row::Active(..));
        // …and the press *moves*: shrunk by a fixed number of pixels and
        // nudged down, which is `pressed_rect` — a ratio would collapse a row
        // this wide rather than depress it.
        let r = pressed_rect(*r, press);
        if warm > 0.0 || press > 0.0 {
            painter.rect_filled(
                r,
                CornerRadius::same(5),
                Color32::from_rgba_unmultiplied(255, 255, 255, (18.0 * warm + 14.0 * press) as u8),
            );
        }
        menu.hovers.ripple(painter, *i, r, 5);
        let ink = if active {
            ACCENT
        } else {
            mix(Color32::from_rgb(169, 177, 214), TEXT, warm)
        };
        if active {
            // A tick, not a filled chip: the row is a thing you can do, and it
            // happens to already be the case.
            let c = egui::pos2(r.left() + ROW_PAD + TICK / 2.0 - 3.0, r.center().y);
            painter.line_segment(
                [egui::pos2(c.x - 3.5, c.y), egui::pos2(c.x - 1.0, c.y + 3.0)],
                Stroke::new(1.6, ACCENT),
            );
            painter.line_segment(
                [
                    egui::pos2(c.x - 1.0, c.y + 3.0),
                    egui::pos2(c.x + 4.0, c.y - 3.5),
                ],
                Stroke::new(1.6, ACCENT),
            );
        }
        painter.text(
            egui::pos2(r.left() + ROW_PAD + TICK, r.center().y),
            Align2::LEFT_CENTER,
            row.label(),
            FontId::proportional(FONT),
            ink,
        );
        if let Some(key) = row.cmd().and_then(|c| keymap.binding_label(c)) {
            painter.text(
                egui::pos2(r.right() - ROW_PAD, r.center().y),
                Align2::RIGHT_CENTER,
                key,
                key_font(FONT - 0.5),
                mix(Color32::from_rgb(115, 122, 162), TEXT_DIM, warm),
            );
        }
    }

    // A hairline highlight along the top edge, the same one the toolbar wears:
    // it is what stops a dark plate on a dark picture from having no edge at
    // all.
    painter.rect_stroke(
        layout.plate,
        CornerRadius::same(super::CARD_ROUNDING),
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 16)),
        StrokeKind::Inside,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: Rect = Rect {
        min: Pos2 { x: 0.0, y: 0.0 },
        max: Pos2 { x: 875.0, y: 600.0 },
    };

    /// Lay a menu out through a real painter, which is what measures the type.
    fn laid_out(menu: &Menu) -> Layout {
        let ctx = egui::Context::default();
        let mut out = None;
        let _ = ctx.run_ui(Default::default(), |ui| {
            out = Some(layout(
                ui.painter(),
                AREA,
                menu,
                &Keymap::default_bindings(),
            ));
        });
        out.expect("layout")
    }

    fn menu() -> Menu {
        Menu::new(
            egui::pos2(100.0, 100.0),
            vec![
                Row::Cmd(Command::ToggleEdit, "Edit mode".into()),
                Row::Separator,
                Row::Active(Command::ZoomFit, "Fit to window".into()),
                Row::Cmd(Command::Quit, "Quit".into()),
            ],
        )
    }

    /// Every row is hittable, a separator is not, and the plate holds all of
    /// them.
    #[test]
    fn every_row_is_a_target_and_the_rules_are_not() {
        let l = laid_out(&menu());
        assert_eq!(l.rows.len(), 3, "three commands, one rule");
        assert_eq!(
            l.rows.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            vec![0, 2, 3]
        );
        for (i, r) in &l.rows {
            assert!(l.plate.contains(r.center()), "row {i} is off the plate");
            assert_eq!(hit(&l, r.center()), Some(*i));
        }
        assert_eq!(
            hit(&l, l.plate.left_top()),
            None,
            "the plate edge is not a row"
        );
    }

    /// The rule the rest of the chrome follows, on the menu's rows too:
    /// instant in, animated out (`delightful-ui` §3).
    #[test]
    fn a_row_lights_at_once_and_fades_when_the_pointer_leaves() {
        let mut m = menu();
        let t0 = std::time::Instant::now();
        m.hot = Some(2);
        m.tick(None, t0);
        assert_eq!(m.hovers.hover(2), 1.0);
        // An open menu with the pointer resting on a row is a still picture —
        // it must not hold the event loop open for as long as you deliberate.
        m.tick(None, t0 + std::time::Duration::from_millis(16));
        assert!(!m.animating(), "a lit row under the pointer is not motion");

        m.hot = None;
        m.tick(None, t0 + std::time::Duration::from_millis(120));
        let half = m.hovers.hover(2);
        assert!(half > 0.2 && half < 0.8, "got {half}");
        assert!(m.animating(), "a fade nobody repaints freezes half-lit");
        m.tick(None, t0 + std::time::Duration::from_millis(500));
        assert_eq!(m.hovers.hover(2), 0.0);
        assert!(!m.animating());
    }

    /// A press counts on the row it went down on and nowhere else — so a
    /// button held while the pointer wanders lifts off the row it left.
    #[test]
    fn the_press_belongs_to_the_row_it_landed_on() {
        let mut m = menu();
        let t0 = std::time::Instant::now();
        m.hot = Some(0);
        m.pressed = Some(0);
        m.tick(None, t0);
        assert_eq!(m.hovers.press(0), 1.0);

        // Still held, but now over a different row: the first row's depress
        // starts coming back up and the new one never took it.
        m.hot = Some(2);
        m.tick(None, t0 + std::time::Duration::from_millis(80));
        assert!(m.hovers.press(0) < 1.0);
        assert_eq!(m.hovers.press(2), 0.0);
        assert_eq!(m.hovers.hover(2), 1.0, "but it is hovered");
    }

    /// A click near the bottom-right corner opens a menu that is still wholly
    /// on screen — the one thing a context menu has to get right.
    #[test]
    fn a_menu_in_the_corner_is_nudged_back_inside() {
        let mut m = menu();
        m.at = egui::pos2(870.0, 596.0);
        let l = laid_out(&m);
        assert!(
            AREA.contains_rect(l.plate),
            "{:?} escaped {AREA:?}",
            l.plate
        );
    }
}
