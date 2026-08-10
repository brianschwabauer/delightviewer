//! The page number, as a control (§6 M7).
//!
//! It was a caption: `page 2 / 40`, bottom-left, saying where you are in a
//! document you could only walk one page at a time. On a forty-page file that
//! is thirty-eight presses of `↓` to reach the end, and the number that knows
//! exactly where you want to be was the one thing on screen you could not
//! touch.
//!
//! So it takes the **scrubbable number**'s grammar, the one the editbar's
//! annotation duration wears and the one every motion tool puts a number in:
//! **drag it sideways to turn pages, click it to type one**. Nothing else about
//! it changes — same words, same corner, same dim grey until the pointer finds
//! it — because the caption was already in the right place and already said the
//! right thing.
//!
//! It lives in **view mode**, which is where a document is read, so it is not
//! part of the editbar and does not belong to a session. It is the app's own
//! control, like the transport strip.

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Rect, Stroke, StrokeKind, Vec2};

use super::{mix, text_width, ACCENT, MARGIN, TEXT, TEXT_DIM};

/// The type size, matching the position indicator it grew out of.
pub const FONT: f32 = super::FONT_SIZE;
/// Padding inside the control's own plate.
const PAD: f32 = 7.0;
const HEIGHT: f32 = 22.0;

/// How far the pointer travels for one page.
///
/// Fourteen points is about the width of the numeral being dragged, so one
/// glyph of travel is one page — and a window's width of drag is sixty-odd
/// pages, which covers nearly every document anybody quick-looks. A page is a
/// bigger step than the duration control's second, and it gets a bigger
/// distance to match: overshooting by a page costs a re-render, and
/// overshooting by a second costs nothing.
pub const PX_PER_PAGE: f32 = 14.0;

/// How far a press has to travel before it is a scrub and not a click that
/// wobbled — the editbar's number's own threshold, for the same reason.
pub const SCRUB_THRESHOLD: f32 = 3.0;

/// The page a scrub that started on `from` and has travelled `dx` screen points
/// reaches, held to the document.
///
/// Computed from where the press went **down** rather than accumulated per
/// frame, so a scrub is exactly reversible: drag out and back and you are on
/// the page you started on.
pub fn scrubbed(from: usize, dx: f32, count: usize) -> usize {
    let step = (dx / PX_PER_PAGE).round() as i64;
    let last = count.saturating_sub(1) as i64;
    (from as i64 + step).clamp(0, last.max(0)) as usize
}

/// What a typed page means, zero-based — `None` when it means nothing, which
/// is the signal to put the old page back.
///
/// Forgiving about spacing and about range (`999` on a three-page file plainly
/// means "the end") and unforgiving about everything else: a field that guesses
/// at `1x2` is a field that turns to a page nobody asked for. **One-based**,
/// because that is the number printed beside it and the number on the paper.
pub fn parse(text: &str, count: usize) -> Option<usize> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    let n: i64 = t.parse().ok()?;
    let last = count.saturating_sub(1) as i64;
    Some((n - 1).clamp(0, last.max(0)) as usize)
}

/// The words the control wears: one-based, with the total, because a page
/// number without a total is a number you cannot judge.
pub fn label(page: usize, count: usize) -> String {
    format!("page {} / {}", page + 1, count)
}

/// Where the control sits — bottom-left, exactly where the caption was.
///
/// `None` for a document with a single page: there is nowhere to jump to, and
/// a control that cannot do anything is worse than no control.
pub fn layout(painter: &Painter, area: Rect, page: usize, count: usize) -> Option<Rect> {
    if count <= 1 {
        return None;
    }
    let width = text_width(painter, &label(page, count), FONT) + PAD * 2.0;
    Some(Rect::from_min_size(
        egui::pos2(area.left() + MARGIN - PAD, area.bottom() - MARGIN - HEIGHT),
        Vec2::new(width, HEIGHT),
    ))
}

/// Is `pos` on the control? The app asks `layout` directly — it needs the
/// rectangle anyway, to put the field in — so this is the tests' spelling of
/// the same question.
#[cfg(test)]
fn hit(painter: &Painter, area: Rect, page: usize, count: usize, pos: egui::Pos2) -> bool {
    layout(painter, area, page, count).is_some_and(|r| r.contains(pos))
}

/// Draw it. `warmth` is the hover amount, `typing` is true while the field is
/// open over it — in which case the digits are the widget's and this paints
/// only the plate and the border that say the keyboard is going there.
pub fn draw(
    painter: &Painter,
    area: Rect,
    page: usize,
    count: usize,
    warmth: f32,
    typing: bool,
) -> Option<Rect> {
    let rect = layout(painter, area, page, count)?;
    if typing {
        // The look the text annotation and the duration number both wear while
        // they are being typed into: a dark plate and an accent border.
        painter.rect_filled(rect, CornerRadius::same(5), super::FIELD_PLATE);
        painter.rect_stroke(
            rect,
            CornerRadius::same(5),
            Stroke::new(1.5, ACCENT),
            StrokeKind::Middle,
        );
        return Some(rect);
    }
    if warmth > 0.0 {
        painter.rect_filled(
            rect,
            CornerRadius::same(5),
            Color32::from_white_alpha((18.0 * warmth.clamp(0.0, 1.0)) as u8),
        );
    }
    painter.text(
        egui::pos2(rect.left() + PAD, rect.center().y),
        Align2::LEFT_CENTER,
        label(page, count),
        FontId::proportional(FONT),
        mix(TEXT_DIM, TEXT, warmth),
    );
    // The hairline under the words: the convention that says "this number is
    // draggable" wherever the app has a scrubbable one, and the only thing
    // that tells you so before you try.
    painter.line_segment(
        [
            egui::pos2(rect.left() + PAD, rect.bottom() - 4.0),
            egui::pos2(rect.right() - PAD, rect.bottom() - 4.0),
        ],
        Stroke::new(1.0, mix(Color32::from_rgb(72, 72, 84), ACCENT, warmth)),
    );
    Some(rect)
}

/// What one frame of the open field came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Typed {
    /// Still open, still being typed into.
    Open,
    /// Enter: land the number.
    Commit,
    /// Esc: put the page back.
    Cancel,
}

/// One frame of the field itself — the digits and the caret inside the plate
/// [`draw`] painted, and the two keys that end it.
///
/// It lives here rather than in the app because a field is a thing that can be
/// *asked* what a keypress did, and the app's copy of these twenty lines could
/// only be asked by hand. The whole of Enter's journey — the widget taking the
/// key, surrendering its focus, and the frame after noticing — happens inside
/// this call, so a test that feeds egui an `Event::Key` runs exactly what a
/// finger runs.
///
/// **`fresh` is cleared on the frame it is used**, which is the whole of the
/// bug it was written for: a field that asks for focus back on *every* frame
/// never lost it, `lost_focus()` is never true, and Enter — whose only spelling
/// is "focus, just now surrendered, with Enter down" — can never be seen. It
/// also re-selected the digits every frame, so the second one typed replaced
/// the first.
pub fn field(ui: &mut egui::Ui, rect: Rect, text: &mut String, fresh: &mut bool) -> Typed {
    let response = ui.put(
        rect,
        egui::TextEdit::singleline(text)
            .font(FontId::proportional(FONT))
            .horizontal_align(egui::Align::Center)
            .vertical_align(egui::Align::Center)
            .margin(egui::Margin::ZERO)
            .frame(egui::Frame::NONE)
            .desired_width(f32::INFINITY),
    );
    if *fresh {
        *fresh = false;
        response.request_focus();
        // Opened with the number selected, so the first digit typed replaces
        // it.
        if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), response.id) {
            let n = text.chars().count();
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::two(
                    egui::text::CCursor::new(0),
                    egui::text::CCursor::new(n),
                )));
            state.store(ui.ctx(), response.id);
        }
        return Typed::Open;
    }
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        return Typed::Cancel;
    }
    if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        return Typed::Commit;
    }
    // Anything else that took the focus away — a click on the picture is
    // handled by the app, and nothing else on screen wants it — gets it back.
    if response.lost_focus() {
        response.request_focus();
    }
    Typed::Open
}

/// The tooltip, above the control, teaching **both** gestures — a number
/// sitting in the corner of a window advertises neither.
pub fn tooltip(painter: &Painter, anchor: Rect, count: usize, warmth: f32) {
    let alpha = warmth.clamp(0.0, 1.0);
    if alpha <= 0.02 {
        return;
    }
    let name = format!("{count} pages · click to type");
    let key = "drag";
    let name_w = text_width(painter, &name, FONT - 0.5);
    let key_w = text_width(painter, key, FONT - 1.0) + 10.0;
    let rect = Rect::from_min_size(
        egui::pos2(anchor.left(), anchor.top() - HEIGHT - 6.0),
        Vec2::new(name_w + key_w + 16.0, HEIGHT),
    );
    let fade = |c: Color32| {
        Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), (c.a() as f32 * alpha) as u8)
    };
    painter.rect_filled(
        rect,
        CornerRadius::same(5),
        fade(Color32::from_rgba_unmultiplied(24, 24, 30, 244)),
    );
    painter.rect_stroke(
        rect,
        CornerRadius::same(5),
        Stroke::new(1.0, fade(Color32::from_rgb(58, 58, 70))),
        StrokeKind::Inside,
    );
    painter.text(
        egui::pos2(rect.left() + 8.0, rect.center().y),
        Align2::LEFT_CENTER,
        name,
        FontId::proportional(FONT - 0.5),
        fade(TEXT),
    );
    painter.text(
        egui::pos2(rect.right() - 8.0, rect.center().y),
        Align2::RIGHT_CENTER,
        key,
        FontId::proportional(FONT - 1.0),
        fade(Color32::from_rgb(140, 168, 210)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scrub is measured from where the press went down, so it is exactly
    /// reversible — and it cannot walk off either end of the document.
    #[test]
    fn a_scrub_turns_pages_and_comes_back_to_where_it_started() {
        assert_eq!(scrubbed(0, 0.0, 40), 0);
        assert_eq!(scrubbed(0, PX_PER_PAGE * 3.0, 40), 3);
        assert_eq!(scrubbed(10, -PX_PER_PAGE * 4.0, 40), 6);
        // Snapped: half a page of travel is no page at all, and most of one is
        // one.
        assert_eq!(scrubbed(5, PX_PER_PAGE * 0.4, 40), 5);
        assert_eq!(scrubbed(5, PX_PER_PAGE * 0.6, 40), 6);
        // Reversible, from anywhere.
        for dx in [-90.0f32, -14.0, -3.0, 0.0, 7.0, 28.0, 140.0] {
            let there = scrubbed(20, dx, 200);
            assert_eq!(scrubbed(there, -dx, 200), 20, "{dx}");
        }
        // Held to the document at both ends.
        assert_eq!(scrubbed(0, -9999.0, 3), 0);
        assert_eq!(scrubbed(0, 9999.0, 3), 2);
        assert_eq!(scrubbed(0, 9999.0, 1), 0);
        // A press that never travels is a click, not a one-page scrub.
        const { assert!(SCRUB_THRESHOLD < PX_PER_PAGE) };
    }

    /// The field is one-based, forgiving about range and unforgiving about
    /// nonsense — a page nobody typed is worse than no jump at all.
    #[test]
    fn a_typed_page_is_one_based_and_clamped() {
        assert_eq!(parse("1", 40), Some(0));
        assert_eq!(parse("40", 40), Some(39));
        assert_eq!(parse("  7 ", 40), Some(6));
        // Past either end is the end, which is plainly what was meant.
        assert_eq!(parse("999", 40), Some(39));
        assert_eq!(parse("0", 40), Some(0));
        assert_eq!(parse("-4", 40), Some(0));
        // Nonsense means nothing, and the caller puts the old page back.
        assert_eq!(parse("", 40), None);
        assert_eq!(parse("1x2", 40), None);
        assert_eq!(parse("last", 40), None);
        assert_eq!(parse("3.5", 40), None);
    }

    /// One frame of the field, driven the way the app drives it.
    fn frame(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        text: &mut String,
        fresh: &mut bool,
    ) -> Typed {
        let rect = Rect::from_min_size(egui::pos2(20.0, 560.0), Vec2::new(90.0, HEIGHT));
        let input = egui::RawInput {
            events,
            ..Default::default()
        };
        let mut out = Typed::Open;
        let _ = ctx.run_ui(input, |ui| {
            out = field(ui, rect, text, fresh);
        });
        out
    }

    fn key(key: egui::Key, pressed: bool) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// **Enter lands the number**, through the same per-frame call the widget
    /// runs under a real finger: the field opens, takes what is typed, and the
    /// frame that carries the Enter key comes back `Commit`.
    ///
    /// This is the arm no scripted step can press, and the bug it is written
    /// for is a field that asked for its focus back every frame — which made
    /// `lost_focus()` permanently false and Enter permanently invisible.
    #[test]
    fn enter_commits_what_was_typed() {
        let ctx = egui::Context::default();
        let mut text = "2".to_string();
        let mut fresh = true;
        assert_eq!(frame(&ctx, vec![], &mut text, &mut fresh), Typed::Open);
        assert!(!fresh, "focus is asked for once, not on every frame");
        // A digit replaces the selected number, and a second one follows it
        // rather than replacing it in turn.
        assert_eq!(
            frame(
                &ctx,
                vec![egui::Event::Text("1".into())],
                &mut text,
                &mut fresh
            ),
            Typed::Open
        );
        assert_eq!(
            frame(
                &ctx,
                vec![egui::Event::Text("7".into())],
                &mut text,
                &mut fresh
            ),
            Typed::Open
        );
        assert_eq!(text, "17");
        // …and Enter lands it.
        assert_eq!(
            frame(
                &ctx,
                vec![key(egui::Key::Enter, true), key(egui::Key::Enter, false)],
                &mut text,
                &mut fresh
            ),
            Typed::Commit
        );
        assert_eq!(parse(&text, 40), Some(16), "page 17, one-based");
    }

    /// Esc puts the page back, and a frame with nothing in it leaves the field
    /// open — a field that closed itself would be one you could not think in.
    #[test]
    fn escape_cancels_and_an_idle_frame_does_nothing() {
        let ctx = egui::Context::default();
        let mut text = "2".to_string();
        let mut fresh = true;
        assert_eq!(frame(&ctx, vec![], &mut text, &mut fresh), Typed::Open);
        assert_eq!(frame(&ctx, vec![], &mut text, &mut fresh), Typed::Open);
        assert_eq!(
            frame(
                &ctx,
                vec![key(egui::Key::Escape, true)],
                &mut text,
                &mut fresh
            ),
            Typed::Cancel
        );
    }

    /// One page is no control: the caption it grew out of does not appear
    /// either, and there is nowhere to jump to.
    #[test]
    fn a_single_page_document_has_no_control() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0));
            assert!(layout(ui.painter(), area, 0, 1).is_none());
            let r = layout(ui.painter(), area, 0, 40).expect("a control");
            // Bottom-left, inside the window, and wide enough for its words.
            assert!(r.left() >= area.left() && r.bottom() <= area.bottom());
            assert!(r.top() > area.center().y, "{r:?}");
            assert!(r.width() > 40.0, "{r:?}");
            assert!(hit(ui.painter(), area, 0, 40, r.center()));
            assert!(!hit(ui.painter(), area, 0, 40, area.center()));
        });
        assert_eq!(label(2, 40), "page 3 / 40");
    }
}
