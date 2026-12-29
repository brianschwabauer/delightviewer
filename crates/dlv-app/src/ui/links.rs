//! Links, over the page.
//!
//! A PDF's links are already drawn: the author underlined the words, or made
//! them blue, or did neither and expected the reader to guess. What the page's
//! raster cannot carry is the one thing a link needs and a printed page never
//! had — the *feedback* that says the pointer has found something and that
//! pressing it will go somewhere.
//!
//! So this draws nothing at all until the pointer is on a link, and then it
//! draws two things: a rule under the box, and a plate saying where it goes.
//! It is deliberately the same bargain [`super::formfill`] strikes with the
//! form's fields — a document whose every link was ruled all the time would be
//! a document with a second author — and the same instant-in, animated-out
//! hover ([`super::hover`]), so a sweep down a page of footnotes leaves the
//! trail that says the whole column is live.
//!
//! **Where it goes is worth saying out loud.** An external link's plate shows
//! the URL, because a link whose destination is invisible until you are
//! already in a browser is the oldest trick on the web and a viewer should not
//! be party to it. An internal one shows the page number, which is what the
//! reader is about to be shown.

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Pos2, Rect, Stroke, StrokeKind, Vec2};

use dlv_doc::link::{Link, Target};

use crate::edit::Mapping;

use super::{text_width, ACCENT, TEXT};

/// The rule under a hovered link, in points at zoom 1. Thin: it is a hint that
/// the pointer has arrived, not a mark on the page.
const RULE: f32 = 1.5;
/// The wash over the box behind it — barely there, and enough to say which
/// words the rule belongs to when two links sit on the same line.
const WASH_ALPHA: u8 = 20;

/// The hint plate's type size and its box.
const FONT: f32 = super::FONT_SIZE - 0.5;
const HINT_HEIGHT: f32 = 22.0;
const HINT_PAD: f32 = 8.0;
/// How far the plate keeps off the window's edge, and off the link it belongs
/// to. The same two numbers the choice list uses, for the same reason: these
/// are the app's one idea of "clear of the thing it points at".
const EDGE: f32 = 8.0;
const GAP: f32 = 6.0;
/// Longest a URL is shown before it is elided in the middle. Wide enough for
/// nearly every link anybody publishes and narrow enough that the plate is
/// still a plate rather than a second window.
const HINT_MAX_W: f32 = 420.0;

/// One link, placed on screen — a borrow, because the draw pass wants the
/// link's target as well as its box and is holding the document open anyway.
pub struct Placed<'a> {
    pub link: &'a Link,
    /// Its box in screen points.
    pub rect: Rect,
}

/// The same links with nothing borrowed, for the **pointer** pass — which goes
/// on to turn a page or spawn a process, and cannot hold a list borrowed out
/// of the document across either ([`super::formfill::Spot`]'s reason, and the
/// same four words of payload).
#[derive(Debug, Clone, Copy)]
pub struct Spot {
    /// The annotation's index in its page's annotation list — the identity to
    /// look the link back up by.
    pub index: usize,
    pub rect: Rect,
}

pub fn place<'a>(mapping: &Mapping, links: impl Iterator<Item = &'a Link>) -> Vec<Placed<'a>> {
    links
        .map(|link| Placed {
            link,
            rect: mapping.rect_to_screen(link.rect),
        })
        .collect()
}

pub fn spots<'a>(mapping: &Mapping, links: impl Iterator<Item = &'a Link>) -> Vec<Spot> {
    links
        .map(|link| Spot {
            index: link.index,
            rect: mapping.rect_to_screen(link.rect),
        })
        .collect()
}

/// The topmost link under `pos`, as an index into `spots`.
///
/// Topmost, because a PDF's annotations are drawn in list order and the last
/// one is the one on top — the rule the fields' hit test and the annotation
/// layer's both follow, so all three agree about what a click means where two
/// things overlap.
pub fn hit(spots: &[Spot], pos: Pos2) -> Option<usize> {
    spots
        .iter()
        .enumerate()
        .rev()
        .find(|(_, s)| s.rect.contains(pos))
        .map(|(i, _)| i)
}

/// What the plate says: the URL, or the page a jump lands on.
///
/// The page is spoken one-based, because that is the number printed on it and
/// the number the corner of the window is showing.
pub fn label(link: &Link) -> String {
    match &link.target {
        Target::Uri(uri) => uri.clone(),
        Target::Page(page) => format!("Page {}", page + 1),
    }
}

/// Draw the hovered link and its hint. Nothing else on the page is touched.
pub fn draw(painter: &Painter, area: Rect, placed: &[Placed], hot: Option<usize>, warmth: f32) {
    let alpha = warmth.clamp(0.0, 1.0);
    if alpha <= 0.02 {
        return;
    }
    let Some(p) = hot.and_then(|i| placed.get(i)) else {
        return;
    };
    painter.rect_filled(
        p.rect,
        CornerRadius::same(2),
        Color32::from_rgba_unmultiplied(
            ACCENT.r(),
            ACCENT.g(),
            ACCENT.b(),
            scale(WASH_ALPHA, alpha),
        ),
    );
    // The rule sits **on** the box's bottom edge rather than under it: a link
    // is a run of words, and an underline that floated below the annotation's
    // own rectangle would drift away from them as the page zoomed.
    let rule = RULE.max(1.0);
    painter.line_segment(
        [
            egui::pos2(p.rect.left(), p.rect.bottom() - rule * 0.5),
            egui::pos2(p.rect.right(), p.rect.bottom() - rule * 0.5),
        ],
        Stroke::new(rule, fade(ACCENT, alpha)),
    );
    hint(painter, area, p.rect, &label(p.link), alpha);
}

/// The plate over a hovered link, saying where it goes.
///
/// Above the link, flipped below it when there is no room — every tooltip on
/// the machine, and the same flip the choice list does under a field. Held
/// inside `area` in both axes, because a link in the corner of a page is still
/// a link and its destination still has to be readable.
fn hint(painter: &Painter, area: Rect, anchor: Rect, text: &str, alpha: f32) {
    let text = elide(painter, text, HINT_MAX_W);
    let rect = hint_rect(
        area,
        anchor,
        text_width(painter, &text, FONT) + HINT_PAD * 2.0,
    );
    painter.rect_filled(
        rect,
        CornerRadius::same(5),
        fade(Color32::from_rgba_unmultiplied(24, 24, 30, 244), alpha),
    );
    painter.rect_stroke(
        rect,
        CornerRadius::same(5),
        Stroke::new(1.0, fade(Color32::from_rgb(59, 66, 97), alpha)),
        StrokeKind::Inside,
    );
    painter.text(
        egui::pos2(rect.left() + HINT_PAD, rect.center().y),
        Align2::LEFT_CENTER,
        &text,
        FontId::proportional(FONT),
        fade(TEXT, alpha),
    );
}

/// Where a plate `width` wide lands over `anchor`. Split out of the painting
/// so the one thing that matters about it — that it is inside the window from
/// every corner a link can be in — can be asserted without a GPU.
fn hint_rect(area: Rect, anchor: Rect, width: f32) -> Rect {
    let above = anchor.top() - HINT_HEIGHT - GAP;
    let y = if above < area.top() + EDGE {
        (anchor.bottom() + GAP).min(area.bottom() - HINT_HEIGHT - EDGE)
    } else {
        above
    };
    let x = anchor
        .left()
        .min(area.right() - width - EDGE)
        .max(area.left() + EDGE);
    Rect::from_min_size(egui::pos2(x, y), Vec2::new(width, HINT_HEIGHT))
}

/// A URL cut down to `max` points, from the **middle**.
///
/// The middle, because the two ends of a URL are the two halves that say
/// anything: the host is who you are about to visit and the tail is usually
/// the document's own name. A URL truncated from the right keeps the host and
/// throws away every way of telling two links on the same site apart.
fn elide(painter: &Painter, text: &str, max: f32) -> String {
    if text_width(painter, text, FONT) <= max {
        return text.to_string();
    }
    // Character boundaries throughout: a URL can carry any UTF-8 at all, and
    // slicing one down the middle of a code point is a panic.
    let chars: Vec<char> = text.chars().collect();
    let mut keep = chars.len();
    while keep > 8 {
        keep -= 2;
        let head: String = chars[..keep.div_ceil(2)].iter().collect();
        let tail: String = chars[chars.len() - keep / 2..].iter().collect();
        let out = format!("{head}…{tail}");
        if text_width(painter, &out, FONT) <= max {
            return out;
        }
    }
    chars.into_iter().take(8).collect()
}

fn fade(c: Color32, t: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), scale(c.a(), t))
}

fn scale(a: u8, t: f32) -> u8 {
    (a as f32 * t.clamp(0.0, 1.0)) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use dlv_doc::edit::Rect as DocRect;

    fn link(index: usize, target: Target, y0: f32, y1: f32) -> Link {
        Link {
            page: 0,
            index,
            rect: DocRect {
                x0: 72.0,
                y0,
                x1: 300.0,
                y1,
            },
            target,
        }
    }

    /// A link is hit where it is drawn, and the one on top wins where two
    /// overlap — the same pair of facts `formfill` proves about a field, and
    /// the reason a click cannot land on a link that is underneath another.
    #[test]
    fn a_link_is_hit_where_it_is_drawn_and_the_last_one_wins() {
        let area = Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 800.0));
        let mapping = Mapping::new(
            area,
            DocRect::from_size(595.0, 842.0),
            crate::gesture::View::default(),
            Vec2::ZERO,
        );
        let links = [
            link(0, Target::Uri("https://example.com".into()), 70.0, 92.0),
            link(1, Target::Page(3), 120.0, 142.0),
            // Laid over the first one, later in the file, so it is on top.
            link(2, Target::Page(0), 70.0, 92.0),
        ];
        let placed = place(&mapping, links.iter());
        let spots = spots(&mapping, links.iter());
        assert_eq!(spots.len(), 3);
        // The two views of the same link agree about where it is, which is
        // what keeps a link hit where it is drawn.
        assert_eq!(placed[0].rect, spots[0].rect);
        assert_eq!(hit(&spots, spots[1].rect.center()), Some(1));
        assert_eq!(hit(&spots, spots[0].rect.center()), Some(2));
        assert_eq!(spots[2].index, 2, "the spot carries the file's own index");
        // The paper between the links is not a link.
        assert_eq!(hit(&spots, area.center_bottom()), None);
    }

    /// A page jump is spoken in the number printed on the page; a URL is
    /// spoken as it is written.
    #[test]
    fn the_hint_says_where_the_link_goes() {
        assert_eq!(label(&link(0, Target::Page(0), 0.0, 1.0)), "Page 1");
        assert_eq!(label(&link(0, Target::Page(41), 0.0, 1.0)), "Page 42");
        assert_eq!(
            label(&link(
                0,
                Target::Uri("https://example.com/a".into()),
                0.0,
                1.0
            )),
            "https://example.com/a"
        );
    }

    /// A URL too long for the plate loses its middle and keeps both ends —
    /// and a very long one is still cut on a character boundary, whatever is
    /// in it.
    #[test]
    fn a_long_url_is_elided_from_the_middle() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            let painter = ui.painter();
            let short = "https://example.com/";
            assert_eq!(elide(painter, short, HINT_MAX_W), short);

            let long = format!("https://example.com/{}/report.pdf", "sections/".repeat(40));
            let cut = elide(painter, &long, HINT_MAX_W);
            assert!(text_width(painter, &cut, FONT) <= HINT_MAX_W, "{cut}");
            assert!(cut.starts_with("https://"), "{cut}");
            assert!(cut.ends_with("report.pdf"), "{cut}");
            assert!(cut.contains('…'), "{cut}");

            // Multi-byte all the way through: the cut is a character boundary
            // or this panics rather than failing.
            let wide = format!("https://例.example/{}", "文書".repeat(200));
            let cut = elide(painter, &wide, HINT_MAX_W);
            assert!(text_width(painter, &cut, FONT) <= HINT_MAX_W, "{cut}");
        });
    }

    /// The plate goes above the link, drops below one at the top of the
    /// window, and never leaves the window sideways — from any corner a link
    /// can be in.
    #[test]
    fn the_hint_stays_inside_the_window() {
        let area = Rect::from_min_size(Pos2::ZERO, Vec2::new(875.0, 600.0));
        let width = 300.0;

        let middle = Rect::from_min_size(egui::pos2(200.0, 300.0), Vec2::new(180.0, 20.0));
        let plate = hint_rect(area, middle, width);
        assert!(plate.bottom() <= middle.top(), "{plate:?}");
        assert_eq!(plate.left(), middle.left(), "it hangs off its own link");

        // At the top of the window there is nowhere above to go.
        let high = Rect::from_min_size(egui::pos2(200.0, 2.0), Vec2::new(180.0, 20.0));
        let plate = hint_rect(area, high, width);
        assert!(plate.top() >= high.bottom(), "{plate:?}");
        assert!(area.contains_rect(plate), "{plate:?}");

        // …and at the right-hand edge it is pulled back rather than clipped.
        let far = Rect::from_min_size(egui::pos2(830.0, 300.0), Vec2::new(40.0, 20.0));
        let plate = hint_rect(area, far, width);
        assert!(area.contains_rect(plate), "{plate:?}");
        assert!(plate.right() <= area.right() - EDGE, "{plate:?}");
    }
}
