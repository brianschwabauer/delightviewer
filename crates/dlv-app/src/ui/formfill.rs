//! Form fields, over the page (§6 M8).
//!
//! The page on screen is a picture pdfium drew, and it already has the
//! document's *saved* answers in it — pdfium renders widget appearances as part
//! of rendering a page. What it cannot have is the answer somebody typed a
//! second ago, which is not in the file yet and will not be until a save.
//!
//! So this draws exactly two things, and nothing else:
//!
//! 1. **The unsaved answers**, each over a plate that hides whatever the raster
//!    has underneath it. A field nobody has touched is left entirely alone —
//!    the picture is already right, and painting over it could only make it
//!    less so.
//! 2. **Where the fields are**, and only while the pointer is on one. A form
//!    whose boxes were outlined all the time would be a form with a second
//!    author, and the boxes are already drawn by whoever made the file.
//!
//! **The plate is white.** A widget's own background colour lives in its `/MK`
//! dictionary, which pdfium does not offer, and the fields of every form ever
//! printed sit on paper. Over a coloured panel the plate is visible until the
//! save — and after the save it is gone, because the saved page is drawn by
//! pdfium with the field's real background. Recorded in §10.

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Pos2, Rect, Stroke, StrokeKind, Vec2};

use dlv_doc::edit::{EditDoc, FillValue};
use dlv_doc::form::{Field, FieldKind};

use crate::edit::Mapping;

use super::{card, mix, text_width, ACCENT, TEXT};

/// The paper a plate is painted with — see the module docs on why it is not the
/// widget's own colour.
const PAPER: Color32 = Color32::from_rgb(255, 255, 255);
/// What a filled-in answer is written in. A form is filled in black ink.
const INK: Color32 = Color32::from_rgb(16, 16, 16);
/// The plate a chosen row of a list box sits on — pdfium's own selection
/// colour, so the preview and the saved page pick the row out the same way.
const HIGHLIGHT: Color32 = Color32::from_rgb(0, 51, 113);

/// How much of a field's height the type in it takes. The same fraction pdfium
/// picks for an auto-sized field, so the preview and the saved page are the
/// same size of letter.
const TYPE_FRACTION: f32 = 0.62;
/// The largest and smallest that ever gets, in **points**, before the view's
/// own zoom multiplies it.
const TYPE_MAX_PT: f32 = 12.0;
const TYPE_MIN_PT: f32 = 6.0;
/// From the left edge of a field to its text — pdfium's own inset.
const INSET_PT: f32 = 2.0;

/// One field, placed on screen.
///
/// A borrow, because drawing wants every one of a field's parts — its value,
/// its options, whether it takes more than one line — and the draw pass is
/// holding the document open anyway.
pub struct Placed<'a> {
    pub field: &'a Field,
    /// Its box in screen points.
    pub rect: Rect,
}

/// The same fields, with nothing borrowed: where each one is, what kind it is,
/// and the identity to answer it by.
///
/// The **pointer** pass works from these rather than from [`Placed`] because it
/// goes on to change the document, and a list borrowed out of the document
/// cannot be held across that. A spot is four words and a form is a few dozen
/// fields, so building them once a frame costs nothing and no lifetime has to
/// travel.
#[derive(Debug, Clone, Copy)]
pub struct Spot {
    /// The widget's index in its page's annotation list.
    pub index: usize,
    pub kind: FieldKind,
    pub rect: Rect,
    pub fillable: bool,
}

/// Every field of `page` where it lands on screen, in the file's own order.
///
/// Unfillable ones come too: they are part of the picture like everything else,
/// and leaving them out would only mean the hit test could not tell "a field
/// you cannot answer" from "no field at all".
pub fn place<'a>(mapping: &Mapping, fields: impl Iterator<Item = &'a Field>) -> Vec<Placed<'a>> {
    fields
        .map(|field| Placed {
            field,
            rect: mapping.rect_to_screen(field.rect),
        })
        .collect()
}

pub fn spots<'a>(mapping: &Mapping, fields: impl Iterator<Item = &'a Field>) -> Vec<Spot> {
    fields
        .map(|field| Spot {
            index: field.index,
            kind: field.kind,
            rect: mapping.rect_to_screen(field.rect),
            fillable: field.is_fillable(),
        })
        .collect()
}

/// The topmost fillable field under `pos`, as an index into `spots`.
///
/// Topmost, because a PDF's annotations are drawn in list order and the last
/// one is the one on top — the same rule the annotation layer's hit test
/// follows, for the same reason.
pub fn hit(spots: &[Spot], pos: Pos2) -> Option<usize> {
    spots
        .iter()
        .enumerate()
        .rev()
        .find(|(_, s)| s.fillable && s.rect.contains(pos))
        .map(|(i, _)| i)
}

/// Draw the unsaved answers and the hover.
///
/// `hot` is the field the pointer is on and `open` the one the editor is over —
/// the editor paints its own plate and border and the widget puts the glyphs
/// in, so this leaves that one's *value* alone (`app.rs::draw_field_editor`,
/// the fifth `TextEdit` in the app and the fourth to wear these clothes).
pub fn draw(
    painter: &Painter,
    placed: &[Placed],
    doc: Option<&EditDoc>,
    scale: f32,
    hot: Option<usize>,
    warmth: f32,
    open: Option<usize>,
) {
    for (i, p) in placed.iter().enumerate() {
        if Some(i) == hot && p.field.is_fillable() && warmth > 0.0 {
            // A hairline in the accent, inside the field's own border rather
            // than over it: the box is the author's and this is only saying
            // that the pointer has found it.
            painter.rect_stroke(
                p.rect,
                CornerRadius::same(2),
                Stroke::new(1.0, fade(ACCENT, warmth)),
                StrokeKind::Inside,
            );
        }
        if Some(i) == open {
            continue;
        }
        let Some(value) = doc.and_then(|d| d.fill_for(p.field.page, p.field.index)) else {
            continue;
        };
        // The plate goes down whatever the answer is — including "off", which
        // is an answer that has to be able to *remove* the tick the raster
        // still has in it. Held **inside** the field's own border by a point,
        // because the border belongs to the author and painting it out would
        // make the box disappear the moment it was answered.
        painter.rect_filled(
            p.rect.shrink((INSET_PT * scale * 0.5).max(0.5)),
            CornerRadius::ZERO,
            PAPER,
        );
        let size = type_size(p.field, scale);
        match value {
            FillValue::Text(text) => {
                draw_text(painter, p.rect, text, size, scale, p.field.multiline)
            }
            FillValue::Toggle(true) => draw_mark(painter, p.rect, p.field.kind),
            FillValue::Toggle(false) => {}
            // A combo box shows the answer and keeps the author's list out of
            // sight; a list box shows the list, with the answer picked out of
            // it — which is what the box on the page already looks like, so
            // the plate has to put it back.
            FillValue::Choice(index) => match p.field.kind {
                FieldKind::List => draw_rows(painter, p.rect, p.field, &[*index], size, scale),
                _ => {
                    let label = p.field.options.get(*index).cloned().unwrap_or_default();
                    draw_text(painter, p.rect, &label, size, scale, false);
                }
            },
            FillValue::Choices(indices) => {
                draw_rows(painter, p.rect, p.field, indices, size, scale)
            }
        }
    }
}

/// The type size a field's answer is written at, in **screen points** — the
/// same arithmetic the editor's own widget uses, so what is typed does not
/// change size the moment it is committed.
pub fn type_size(field: &Field, scale: f32) -> f32 {
    let by_height = if field.multiline {
        TYPE_MAX_PT
    } else {
        field.rect.height() * TYPE_FRACTION
    };
    (by_height.clamp(TYPE_MIN_PT, TYPE_MAX_PT) * scale).max(7.0)
}

/// Where the first line of an answer starts, in screen points.
pub fn text_origin(rect: Rect, size: f32, multiline: bool, scale: f32) -> Pos2 {
    let x = rect.left() + INSET_PT * scale;
    match multiline {
        // A multi-line field fills from its top, which is where its first row
        // is; a single-line one is centred on its own middle.
        true => egui::pos2(x, rect.top() + INSET_PT * scale),
        false => egui::pos2(x, rect.center().y - size * 0.5),
    }
}

fn draw_text(painter: &Painter, rect: Rect, text: &str, size: f32, scale: f32, multiline: bool) {
    let origin = text_origin(rect, size, multiline, scale);
    for (row, line) in text.split('\n').enumerate() {
        if !multiline && row > 0 {
            break;
        }
        painter.text(
            egui::pos2(origin.x, origin.y + row as f32 * size * 1.2),
            Align2::LEFT_TOP,
            line,
            FontId::proportional(size),
            INK,
        );
    }
}

/// A list box's own rows, in the author's order, with the chosen ones on a
/// highlight — the way pdfium draws a list box, and so the way the page will
/// look once the answer is in the file.
///
/// A row past the bottom of the box is not drawn: a list with more options than
/// it has room for scrolls in a real viewer, and the top of it is what a reader
/// who has not scrolled is looking at.
fn draw_rows(
    painter: &Painter,
    rect: Rect,
    field: &Field,
    chosen: &[usize],
    size: f32,
    scale: f32,
) {
    let inset = INSET_PT * scale;
    let row = size * 1.25;
    for (i, label) in field.options.iter().enumerate() {
        let top = rect.top() + inset + i as f32 * row;
        if top + row > rect.bottom() {
            break;
        }
        let line = Rect::from_min_size(
            egui::pos2(rect.left() + inset, top),
            Vec2::new((rect.width() - inset * 2.0).max(0.0), row),
        );
        let on = chosen.contains(&i);
        if on {
            painter.rect_filled(line, CornerRadius::ZERO, HIGHLIGHT);
        }
        painter.text(
            egui::pos2(line.left() + inset, line.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(size),
            if on { PAPER } else { INK },
        );
    }
}

/// A tick in a box, a dot in a circle. Drawn rather than typed because the
/// glyph a PDF uses for either is in a font (ZapfDingbats) the app does not
/// carry, and a check mark is two lines.
fn draw_mark(painter: &Painter, rect: Rect, kind: FieldKind) {
    let r = rect.shrink(rect.width().min(rect.height()) * 0.25);
    if kind == FieldKind::Radio {
        painter.circle_filled(rect.center(), r.width().min(r.height()) / 2.0, INK);
        return;
    }
    let w = (rect.height() * 0.14).clamp(1.0, 3.0);
    painter.line_segment(
        [
            egui::pos2(r.left(), r.center().y),
            egui::pos2(r.left() + r.width() * 0.36, r.bottom()),
        ],
        Stroke::new(w, INK),
    );
    painter.line_segment(
        [
            egui::pos2(r.left() + r.width() * 0.36, r.bottom()),
            egui::pos2(r.right(), r.top()),
        ],
        Stroke::new(w, INK),
    );
}

// ── The choice popup ───────────────────────────────────────────────────────

/// A combo box's or a list box's options, offered under it.
///
/// It wears the right-click menu's clothes — the same plate, the same row
/// height, the same instant-in/animated-out hover — because it is the same kind
/// of thing: a short list of the choices available *here*, at the point of the
/// pointer. What it does not have is keys beside the rows, since these are the
/// document's words rather than the app's commands.
///
/// One list serves both kinds of choice field, and `multi` is the whole
/// difference: a combo box (and a single-select list box) is answered by the
/// click that closes the list, while a multi-select list box is answered a row
/// at a time and the set lands when the list goes away.
pub struct Choices {
    /// The field being chosen for.
    pub page: usize,
    pub index: usize,
    pub options: Vec<String>,
    /// Which options are on right now, so the open list can pick them out —
    /// and, while `multi`, the answer being assembled.
    pub selected: Vec<usize>,
    /// The author let this field hold more than one answer at once.
    pub multi: bool,
    /// The field's own box on screen, which the list hangs under.
    pub anchor: Rect,
    pub hot: Option<usize>,
    pub pressed: Option<usize>,
}

const ROW_H: f32 = 23.0;
const PAD: f32 = 5.0;
const ROW_PAD: f32 = 10.0;
const FONT: f32 = 12.5;
/// How far the list keeps off the window's edge when it has to be nudged back.
const EDGE: f32 = 8.0;

/// Where the list and its rows land.
pub struct ChoiceLayout {
    pub plate: Rect,
    pub rows: Vec<Rect>,
}

pub fn choice_layout(painter: &Painter, area: Rect, menu: &Choices) -> ChoiceLayout {
    let widest = menu
        .options
        .iter()
        .map(|o| text_width(painter, o, FONT))
        .fold(0.0f32, f32::max);
    let width = (widest + ROW_PAD * 2.0 + PAD * 2.0).max(menu.anchor.width());
    let height = menu.options.len() as f32 * ROW_H + PAD * 2.0;
    // Under the box it belongs to, flipped above it when there is no room —
    // which is what every drop-down on the machine does.
    let below = menu.anchor.bottom() + 2.0;
    let y = if below + height > area.bottom() - EDGE {
        (menu.anchor.top() - height - 2.0).max(area.top() + EDGE)
    } else {
        below
    };
    let x = menu
        .anchor
        .left()
        .min(area.right() - width - EDGE)
        .max(area.left() + EDGE);
    let plate = Rect::from_min_size(egui::pos2(x, y), Vec2::new(width, height));
    let rows = (0..menu.options.len())
        .map(|i| {
            Rect::from_min_size(
                egui::pos2(plate.left() + PAD, plate.top() + PAD + i as f32 * ROW_H),
                Vec2::new(plate.width() - PAD * 2.0, ROW_H),
            )
        })
        .collect();
    ChoiceLayout { plate, rows }
}

pub fn choice_hit(layout: &ChoiceLayout, pos: Pos2) -> Option<usize> {
    layout.rows.iter().position(|r| r.contains(pos))
}

pub fn draw_choices(painter: &Painter, area: Rect, menu: &Choices) {
    let layout = choice_layout(painter, area, menu);
    card(painter, layout.plate);
    for (i, r) in layout.rows.iter().enumerate() {
        let warm = if Some(i) == menu.hot { 1.0 } else { 0.0 };
        if warm > 0.0 {
            painter.rect_filled(*r, CornerRadius::same(5), Color32::from_white_alpha(18));
        }
        let current = menu.selected.contains(&i);
        let ink = if current {
            ACCENT
        } else {
            mix(Color32::from_rgb(169, 177, 214), TEXT, warm)
        };
        painter.text(
            egui::pos2(r.left() + ROW_PAD, r.center().y),
            Align2::LEFT_CENTER,
            &menu.options[i],
            FontId::proportional(FONT),
            ink,
        );
    }
}

fn fade(c: Color32, t: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), (255.0 * t.clamp(0.0, 1.0)) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dlv_doc::edit::Rect as DocRect;

    fn field(kind: FieldKind, x0: f32, y0: f32, x1: f32, y1: f32) -> Field {
        Field {
            page: 0,
            index: 0,
            name: "f".into(),
            kind,
            rect: DocRect { x0, y0, x1, y1 },
            value: String::new(),
            checked: false,
            options: vec!["Red".into(), "Green".into()],
            selected: Vec::new(),
            multiselect: false,
            multiline: false,
            read_only: false,
        }
    }

    /// A field lands where the mapping puts it, and the hit test finds it
    /// there and nowhere else.
    #[test]
    fn a_field_is_hit_where_it_is_drawn() {
        let area = Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 800.0));
        let mapping = Mapping::new(
            area,
            DocRect::from_size(595.0, 842.0),
            crate::gesture::View::default(),
            Vec2::ZERO,
        );
        let one = field(FieldKind::Text, 180.0, 118.0, 500.0, 144.0);
        let two = field(FieldKind::Other, 180.0, 300.0, 500.0, 330.0);
        let fields = [one, two];
        let placed = place(&mapping, fields.iter());
        let spots = spots(&mapping, fields.iter());
        assert_eq!(placed.len(), 2);
        assert!(placed[0].rect.width() > 0.0 && placed[0].rect.height() > 0.0);
        // The two views of the same field agree about where it is, which is
        // what keeps a field hit where it is drawn.
        assert_eq!(placed[0].rect, spots[0].rect);
        assert_eq!(hit(&spots, spots[0].rect.center()), Some(0));
        // The page's own paper is not a field, and neither is a widget the
        // viewer cannot answer.
        assert_eq!(hit(&spots, spots[1].rect.center()), None);
        assert_eq!(hit(&spots, area.left_top()), None);
    }

    /// The list hangs under its box, and flips above it at the bottom of the
    /// window rather than running off the edge.
    #[test]
    fn the_choice_list_stays_inside_the_window() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let area = Rect::from_min_size(Pos2::ZERO, Vec2::new(875.0, 600.0));
            let mut menu = Choices {
                page: 0,
                index: 5,
                options: vec!["Red".into(), "Green".into(), "Blue".into()],
                selected: vec![1],
                multi: false,
                anchor: Rect::from_min_size(egui::pos2(100.0, 200.0), Vec2::new(90.0, 22.0)),
                hot: None,
                pressed: None,
            };
            let layout = choice_layout(ui.painter(), area, &menu);
            assert_eq!(layout.rows.len(), 3);
            assert!(
                layout.plate.top() >= menu.anchor.bottom(),
                "{layout:?}",
                layout = layout.plate
            );
            // At least as wide as the box it belongs to, so it does not look
            // like a list for something else.
            assert!(layout.plate.width() >= menu.anchor.width());
            assert_eq!(choice_hit(&layout, layout.rows[2].center()), Some(2));
            assert_eq!(choice_hit(&layout, area.right_bottom()), None);

            // Down at the bottom edge it opens upwards.
            menu.anchor = Rect::from_min_size(egui::pos2(100.0, 585.0), Vec2::new(90.0, 22.0));
            let flipped = choice_layout(ui.painter(), area, &menu);
            assert!(
                flipped.plate.bottom() <= menu.anchor.top(),
                "{:?}",
                flipped.plate
            );
            assert!(flipped.plate.top() >= area.top());
        });
    }

    /// The type size never collapses to nothing in a short field and never
    /// grows past a form's own point size in a tall one.
    #[test]
    fn the_type_size_is_held_between_two_bounds() {
        let tiny = field(FieldKind::Text, 0.0, 0.0, 100.0, 4.0);
        let tall = field(FieldKind::Text, 0.0, 0.0, 100.0, 90.0);
        assert!(type_size(&tiny, 1.0) >= 7.0);
        assert!(type_size(&tall, 1.0) <= TYPE_MAX_PT + 0.01);
        // Zoom multiplies it, which is what keeps the answer the same size as
        // the page it is on.
        assert!(type_size(&tall, 2.0) > type_size(&tall, 1.0));
    }
}
