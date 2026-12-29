//! The text on a PDF page: every character pdfium found on it, in pdfium's
//! order, each with its box. The app selects, copies and searches with it.
//!
//! The boxes are in the same frame as [`crate::link::Link::rect`]: page
//! points, y-down from the top-left of the box the viewer is looking through.
//!
//! ## Hostile documents
//!
//! A page can claim millions of characters, so a layer stops at
//! [`MAX_CHARS`]. A character whose box is not finite is skipped, and so is
//! one pdfium cannot name as Unicode.
//!
//! ## Threading
//!
//! [`read`] runs inside pdfium and does **not** take the lock: its caller
//! (`PdfDoc::text`) already holds it, and the mutex is not reentrant.
//! Everything else here is plain data.

use std::ops::Range;

use pdfium_render::prelude::PdfPage;

use crate::edit::{Point, Rect};

/// The most characters one page's layer holds.
pub const MAX_CHARS: usize = 200_000;

/// One character on the page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextChar {
    pub ch: char,
    /// Page points, y-down. Empty for the spaces and line breaks pdfium
    /// adds between words and lines itself.
    pub rect: Rect,
}

impl TextChar {
    /// Does it take up room on the page? Only those are hit and highlighted.
    pub fn has_box(&self) -> bool {
        self.rect.width() > 0.0 && self.rect.height() > 0.0
    }
}

/// One page's characters, with the lines they make up.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TextLayer {
    chars: Vec<TextChar>,
    /// Each line as a range of `chars`, in order and covering all of them.
    lines: Vec<Range<usize>>,
    /// The box around each line's boxed characters, if it has any.
    line_rects: Vec<Option<Rect>>,
}

impl TextLayer {
    pub fn new(chars: Vec<TextChar>) -> TextLayer {
        let lines = split_lines(&chars);
        let line_rects = lines
            .iter()
            .map(|line| union(chars[line.clone()].iter().filter(|c| c.has_box())))
            .collect();
        TextLayer {
            chars,
            lines,
            line_rects,
        }
    }

    pub fn chars(&self) -> &[TextChar] {
        &self.chars
    }

    pub fn len(&self) -> usize {
        self.chars.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    /// The character under `p`, if `p` is on a line of text. A point in the
    /// gap between two words counts as on the line, and gets the nearer one.
    pub fn hit(&self, p: Point) -> Option<usize> {
        let line = self
            .line_rects
            .iter()
            .position(|r| r.is_some_and(|r| r.contains(p)))?;
        self.nearest_in_line(line, p)
    }

    /// The character nearest `p`, on the line nearest `p`. What a drag that
    /// has left the text extends the selection to.
    pub fn nearest(&self, p: Point) -> Option<usize> {
        let line = self
            .line_rects
            .iter()
            .enumerate()
            .filter_map(|(i, r)| r.map(|r| (i, distance(r, p))))
            .min_by(|a, b| a.1.total_cmp(&b.1))?
            .0;
        self.nearest_in_line(line, p)
    }

    fn nearest_in_line(&self, line: usize, p: Point) -> Option<usize> {
        self.lines[line]
            .clone()
            .filter(|&i| self.chars[i].has_box())
            .min_by(|&a, &b| {
                let key = |i: usize| {
                    let r = self.chars[i].rect;
                    let dx = (r.x0 - p.x).max(p.x - r.x1).max(0.0);
                    (dx, (r.center().x - p.x).abs())
                };
                let (ka, kb) = (key(a), key(b));
                ka.0.total_cmp(&kb.0).then(ka.1.total_cmp(&kb.1))
            })
    }

    /// The index of the line `i` is on.
    fn line_of(&self, i: usize) -> usize {
        self.lines.partition_point(|line| line.end <= i)
    }

    /// The word around character `i`: letters, digits and `_`, with an
    /// apostrophe inside a word counted as part of it. A character that is
    /// not part of a word is its own selection.
    pub fn word_at(&self, i: usize) -> Range<usize> {
        if i >= self.chars.len() {
            return i..i;
        }
        let line = self.lines[self.line_of(i)].clone();
        let in_word = |j: usize| -> bool {
            let c = self.chars[j].ch;
            if c.is_alphanumeric() || c == '_' {
                return true;
            }
            // An apostrophe between two word characters: "don't".
            matches!(c, '\'' | '\u{2019}')
                && j > line.start
                && j + 1 < line.end
                && is_word_char(self.chars[j - 1].ch)
                && is_word_char(self.chars[j + 1].ch)
        };
        if !in_word(i) {
            return i..i + 1;
        }
        let mut start = i;
        while start > line.start && in_word(start - 1) {
            start -= 1;
        }
        let mut end = i + 1;
        while end < line.end && in_word(end) {
            end += 1;
        }
        start..end
    }

    /// The line around character `i`, without the line break that ends it.
    pub fn line_at(&self, i: usize) -> Range<usize> {
        if i >= self.chars.len() {
            return i..i;
        }
        let line = self.lines[self.line_of(i)].clone();
        let mut end = line.end;
        while end > line.start && matches!(self.chars[end - 1].ch, '\r' | '\n') {
            end -= 1;
        }
        line.start..end
    }

    /// One box per line for the characters in `range`, around the boxed ones
    /// among them, in reading order.
    pub fn runs(&self, range: Range<usize>) -> Vec<Rect> {
        let end = range.end.min(self.chars.len());
        if range.start >= end {
            return Vec::new();
        }
        let first = self.line_of(range.start);
        let last = self.line_of(end - 1);
        (first..=last)
            .filter_map(|line| {
                let span = &self.lines[line];
                let from = span.start.max(range.start);
                let to = span.end.min(end);
                union(self.chars[from..to].iter().filter(|c| c.has_box()))
            })
            .collect()
    }

    /// The characters in `range` as text to copy: line breaks become `\n`,
    /// other control characters are dropped, and there is no newline at the
    /// end.
    pub fn text(&self, range: Range<usize>) -> String {
        let end = range.end.min(self.chars.len());
        let mut out = String::new();
        let mut after_cr = false;
        for c in self.chars.get(range.start..end).unwrap_or_default() {
            match c.ch {
                '\r' => out.push('\n'),
                '\n' if after_cr => {}
                '\n' | '\t' => out.push(c.ch),
                ch if ch.is_control() => {}
                ch => out.push(ch),
            }
            after_cr = c.ch == '\r';
        }
        while out.ends_with('\n') {
            out.pop();
        }
        out
    }

    /// Every place `query` occurs on the page, ignoring case: plain substring
    /// matches, left to right, not overlapping. Each is a range of chars.
    pub fn find(&self, query: &str) -> Vec<Range<usize>> {
        let needle: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
        if needle.is_empty() {
            return Vec::new();
        }
        // The page folded the same way, each folded char remembering the
        // char it came from.
        let mut folded: Vec<(char, usize)> = Vec::with_capacity(self.chars.len());
        for (i, c) in self.chars.iter().enumerate() {
            folded.extend(c.ch.to_lowercase().map(|l| (l, i)));
        }
        let mut out = Vec::new();
        let mut at = 0;
        while at + needle.len() <= folded.len() {
            let hit = folded[at..at + needle.len()]
                .iter()
                .zip(&needle)
                .all(|((a, _), b)| a == b);
            if !hit {
                at += 1;
                continue;
            }
            let start = folded[at].1;
            let end = folded[at + needle.len() - 1].1 + 1;
            out.push(start..end);
            at += needle.len();
            // A match that ended part-way through a char's folding (one char
            // folding to two) leaves the rest of it out of the next match.
            while at < folded.len() && folded[at].1 < end {
                at += 1;
            }
        }
        out
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The box around `rects`, or `None` when there are none.
fn union<'a>(chars: impl Iterator<Item = &'a TextChar>) -> Option<Rect> {
    chars.map(|c| c.rect).reduce(|a, b| Rect {
        x0: a.x0.min(b.x0),
        y0: a.y0.min(b.y0),
        x1: a.x1.max(b.x1),
        y1: a.y1.max(b.y1),
    })
}

/// How far `p` is from `r`; zero inside it.
fn distance(r: Rect, p: Point) -> f32 {
    let dx = (r.x0 - p.x).max(p.x - r.x1).max(0.0);
    let dy = (r.y0 - p.y).max(p.y - r.y1).max(0.0);
    dx.hypot(dy)
}

/// Where the lines are. A line ends after a run of line-break characters, or
/// where the next boxed character no longer sits beside the previous one (its
/// box overlaps less than half the shorter one's height).
fn split_lines(chars: &[TextChar]) -> Vec<Range<usize>> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut last: Option<Rect> = None;
    for (i, c) in chars.iter().enumerate() {
        if matches!(c.ch, '\r' | '\n') {
            let next_breaks = chars
                .get(i + 1)
                .is_some_and(|n| matches!(n.ch, '\r' | '\n'));
            if !next_breaks {
                lines.push(start..i + 1);
                start = i + 1;
                last = None;
            }
            continue;
        }
        if !c.has_box() {
            continue;
        }
        if let Some(prev) = last {
            let overlap = prev.y1.min(c.rect.y1) - prev.y0.max(c.rect.y0);
            if i > start && overlap < 0.5 * prev.height().min(c.rect.height()) {
                lines.push(start..i);
                start = i;
            }
        }
        last = Some(c.rect);
    }
    if start < chars.len() {
        lines.push(start..chars.len());
    }
    lines
}

/// The text layer of `page`. The caller holds `vector::pdf::lock()`.
///
/// A page with no text, or one pdfium cannot read the text of, has an empty
/// layer.
pub(crate) fn read(page: &PdfPage) -> TextLayer {
    let Ok(text) = page.text() else {
        return TextLayer::default();
    };
    let all = text.chars();
    let count = all.len().min(MAX_CHARS);
    let frame = crate::pdfsave::shown_of(page);
    let mut chars = Vec::with_capacity(count);
    for index in 0..count {
        let Ok(c) = all.get(index) else { continue };
        let Some(ch) = c.unicode_char() else { continue };
        let bounds = c.loose_bounds().or_else(|_| c.tight_bounds());
        let rect = match bounds {
            Ok(b) => {
                let edges = [
                    b.left().value,
                    b.top().value,
                    b.right().value,
                    b.bottom().value,
                ];
                if !edges.iter().all(|v| v.is_finite()) {
                    continue;
                }
                frame.rect(edges[0], edges[1], edges[2], edges[3])
            }
            // No box at all is what pdfium answers for some of the
            // characters it made up itself; they still read as text.
            Err(_) => Rect::default(),
        };
        if !(rect.x0.is_finite()
            && rect.y0.is_finite()
            && rect.x1.is_finite()
            && rect.y1.is_finite())
        {
            continue;
        }
        chars.push(TextChar { ch, rect });
    }
    TextLayer::new(chars)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lays `lines` out one under the other, each char 10 wide and 12 tall,
    /// with a `\r\n` pdfium-style between lines.
    fn layer(lines: &[&str]) -> TextLayer {
        let mut chars = Vec::new();
        for (row, line) in lines.iter().enumerate() {
            if row > 0 {
                for ch in ['\r', '\n'] {
                    chars.push(TextChar {
                        ch,
                        rect: Rect::default(),
                    });
                }
            }
            let y = row as f32 * 20.0;
            for (col, ch) in line.chars().enumerate() {
                let x = col as f32 * 10.0;
                chars.push(TextChar {
                    ch,
                    rect: Rect {
                        x0: x,
                        y0: y,
                        x1: x + 10.0,
                        y1: y + 12.0,
                    },
                });
            }
        }
        TextLayer::new(chars)
    }

    fn word(layer: &TextLayer, i: usize) -> String {
        layer.text(layer.word_at(i))
    }

    #[test]
    fn words_stop_at_spaces_and_punctuation_and_keep_inner_apostrophes() {
        let l = layer(&["don't stop, now_x 'quoted'"]);
        assert_eq!(word(&l, 0), "don't");
        assert_eq!(word(&l, 3), "don't");
        assert_eq!(word(&l, 7), "stop");
        // The comma is its own selection, and so is a space.
        assert_eq!(word(&l, 10), ",");
        assert_eq!(word(&l, 11), " ");
        assert_eq!(word(&l, 14), "now_x");
        // Quotes around a word are not part of it.
        assert_eq!(word(&l, 18), "'");
        assert_eq!(word(&l, 20), "quoted");
    }

    #[test]
    fn a_word_does_not_run_across_a_line_break() {
        let l = layer(&["end", "start"]);
        assert_eq!(word(&l, 1), "end");
        assert_eq!(word(&l, 6), "start");
    }

    #[test]
    fn lines_split_at_breaks_and_where_boxes_stop_overlapping() {
        let l = layer(&["first line", "second"]);
        assert_eq!(l.text(l.line_at(3)), "first line");
        assert_eq!(l.text(l.line_at(14)), "second");
        // No break characters, but the second box sits below the first.
        let mut chars = layer(&["ab"]).chars().to_vec();
        chars.push(TextChar {
            ch: 'c',
            rect: Rect {
                x0: 0.0,
                y0: 30.0,
                x1: 10.0,
                y1: 42.0,
            },
        });
        let l = TextLayer::new(chars);
        assert_eq!(l.line_at(0), 0..2);
        assert_eq!(l.line_at(2), 2..3);
    }

    #[test]
    fn hits_land_on_lines_and_gaps_between_words_count() {
        let l = layer(&["ab cd", "ef"]);
        assert_eq!(l.hit(Point::new(5.0, 6.0)), Some(0));
        assert_eq!(l.hit(Point::new(15.0, 6.0)), Some(1));
        // Off to the right of the first line, and in the gap between lines.
        assert_eq!(l.hit(Point::new(80.0, 6.0)), None);
        assert_eq!(l.hit(Point::new(5.0, 16.0)), None);
        // `nearest` still finds the end of the line.
        assert_eq!(l.nearest(Point::new(80.0, 6.0)), Some(4));
        assert_eq!(l.nearest(Point::new(5.0, 60.0)), Some(7));
    }

    #[test]
    fn runs_are_one_box_per_line() {
        let l = layer(&["hello world", "next"]);
        // From "world" through "ne".
        let runs = l.runs(6..15);
        assert_eq!(runs.len(), 2, "{runs:?}");
        assert_eq!(
            runs[0],
            Rect {
                x0: 60.0,
                y0: 0.0,
                x1: 110.0,
                y1: 12.0
            }
        );
        assert_eq!(
            runs[1],
            Rect {
                x0: 0.0,
                y0: 20.0,
                x1: 20.0,
                y1: 32.0
            }
        );
        assert!(l.runs(3..3).is_empty());
    }

    #[test]
    fn copied_text_uses_plain_newlines_and_has_none_at_the_end() {
        let l = layer(&["one", "two", ""]);
        assert_eq!(l.text(0..l.len()), "one\ntwo");
        let mut chars = layer(&["a"]).chars().to_vec();
        for ch in ['\r', '\u{2}', 'b', '\t', 'c', '\n'] {
            chars.push(TextChar {
                ch,
                rect: Rect::default(),
            });
        }
        assert_eq!(TextLayer::new(chars).text(0..7), "a\nb\tc");
    }

    #[test]
    fn find_folds_case_and_does_not_overlap() {
        let l = layer(&["The cat, THE hat", "aaa"]);
        assert_eq!(l.find("the"), vec![0..3, 9..12]);
        assert_eq!(l.find("HAT"), vec![13..16]);
        assert_eq!(l.find("aa"), vec![18..20]);
        assert!(l.find("").is_empty());
        assert!(l.find("dog").is_empty());
        // Unicode folding, not ASCII only.
        let l = layer(&["ÉCOLE École"]);
        assert_eq!(l.find("école"), vec![0..5, 6..11]);
    }

    fn fixture(name: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join(name)
    }

    /// **One** PDF test in this module, for the reason `vector.rs` gives.
    #[test]
    fn a_pdf_page_has_its_text_in_order_inside_the_page() {
        use crate::vector::VectorDoc;
        let doc = match crate::vector::pdf::PdfDoc::open(&fixture("n-doc-3p.pdf"), None) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("skipping: {e}");
                return;
            }
        };
        let (w, h) = doc.page_size(0).expect("page size");
        let layer = doc.text(0);
        let all = layer.text(0..layer.len());
        assert!(all.starts_with("PAGE ONE\nFine print"), "{all:?}");
        assert!(all.contains("the quick brown fox"), "{all:?}");
        // Every boxed char is inside the page, y-down: the heading is near the
        // top and the fine print below it.
        for c in layer.chars().iter().filter(|c| c.has_box()) {
            let r = c.rect;
            assert!(
                r.x0 >= -1.0 && r.y0 >= -1.0 && r.x1 <= w + 1.0 && r.y1 <= h + 1.0,
                "{c:?} is off a {w}x{h} page"
            );
        }
        let heading = layer.find("PAGE ONE")[0].clone();
        let fox = layer.find("fox")[0].clone();
        assert!(heading.start < fox.start, "pdfium order is reading order");
        let (top, below) = (layer.runs(heading)[0], layer.runs(fox)[0]);
        assert!(top.y0 < h / 3.0 && top.y1 < below.y0, "{top:?} {below:?}");
        // A double-click on "quick" picks the word, a triple-click its line.
        let quick = layer.find("quick")[0].start + 1;
        assert_eq!(layer.text(layer.word_at(quick)), "quick");
        let line = layer.text(layer.line_at(quick));
        assert!(
            line.starts_with("Fine print") && line.ends_with("0123456789."),
            "{line:?}"
        );

        // Search, page by page: counts per page, case folded, and nothing
        // that would only match with the end of one page run into the next.
        let counts: Vec<usize> = (0..3).map(|p| doc.text(p).find("one").len()).collect();
        assert_eq!(counts, [2, 1, 1]);
        let pages: Vec<usize> = (0..3).map(|p| doc.text(p).find("page two").len()).collect();
        assert_eq!(pages, [0, 1, 0]);
        assert!((0..3).all(|p| doc.text(p).find("three.page").is_empty()));
        // Past the end, a page with no text.
        assert!(doc.text(9).is_empty());
        drop(doc);

        // A scan has pixels and no characters.
        let scan = crate::vector::pdf::PdfDoc::open(&fixture("s-scan-1p.pdf"), None).expect("scan");
        assert!(scan.text(0).is_empty());
        drop(scan);

        rotated_pages_put_every_overlay_on_its_ink();
        a_landscape_page_reads_by_word_and_line_on_screen();
    }

    /// A landscape page stored portrait with `/Rotate 90`, its text turned in
    /// page space so it reads left to right on screen: words, lines and runs
    /// come from the boxes as shown, so it selects like any page.
    fn a_landscape_page_reads_by_word_and_line_on_screen() {
        use crate::vector::VectorDoc;
        let doc = crate::vector::pdf::PdfDoc::open(&fixture("zu-landscape-90.pdf"), None)
            .expect("the landscape fixture");
        let (w, h) = doc.page_size(0).expect("page size");
        assert!(w > h, "shown landscape: {w}x{h}");
        let layer = doc.text(0);
        assert_eq!(
            layer.text(0..layer.len()),
            "Landscape scan first line\nsecond line of words"
        );
        let first = layer.find("first")[0].start + 2;
        assert_eq!(layer.text(layer.word_at(first)), "first");
        assert_eq!(
            layer.text(layer.line_at(first)),
            "Landscape scan first line"
        );
        // Across the break: one box per line, each a wide strip, the first
        // above the second.
        let span = layer.find("scan")[0].start..layer.find("second")[0].end;
        let runs = layer.runs(span);
        assert_eq!(runs.len(), 2, "{runs:?}");
        for r in &runs {
            assert!(r.width() > 2.0 * r.height(), "a line box is wide: {r:?}");
        }
        assert!(runs[0].y1 <= runs[1].y0, "{runs:?}");
        // And the first line's box is on its ink.
        let img = doc.render(0, w as u32, h as u32).expect("render");
        let drawn = ink(&img, grown(runs[0], 3.0)).expect("ink of the first line");
        let error = [
            (runs[0].x0 - drawn.x0).abs(),
            (runs[0].x1 - drawn.x1).abs(),
            (runs[0].y0 - drawn.y0).abs(),
            (runs[0].y1 - drawn.y1).abs(),
        ]
        .into_iter()
        .fold(0.0f32, f32::max);
        assert!(error < 6.0, "{:?} vs ink {drawn:?}", runs[0]);
    }

    /// The box around the dark pixels of `img` inside `within`.
    fn ink(img: &crate::vector::PageImage, within: Rect) -> Option<Rect> {
        let (w, h) = (img.width as i32, img.height as i32);
        let x0 = (within.x0.floor() as i32).clamp(0, w);
        let x1 = (within.x1.ceil() as i32).clamp(0, w);
        let y0 = (within.y0.floor() as i32).clamp(0, h);
        let y1 = (within.y1.ceil() as i32).clamp(0, h);
        let mut found: Option<Rect> = None;
        for y in y0..y1 {
            for x in x0..x1 {
                let p = &img.rgba[((y * w + x) * 4) as usize..][..4];
                if (p[0] as u32 + p[1] as u32 + p[2] as u32) < 384 {
                    let px = Rect {
                        x0: x as f32,
                        y0: y as f32,
                        x1: x as f32 + 1.0,
                        y1: y as f32 + 1.0,
                    };
                    found = Some(match found {
                        Some(r) => Rect {
                            x0: r.x0.min(px.x0),
                            y0: r.y0.min(px.y0),
                            x1: r.x1.max(px.x1),
                            y1: r.y1.max(px.y1),
                        },
                        None => px,
                    });
                }
            }
        }
        found
    }

    fn grown(r: Rect, by: f32) -> Rect {
        Rect {
            x0: r.x0 - by,
            y0: r.y0 - by,
            x1: r.x1 + by,
            y1: r.y1 + by,
        }
    }

    fn inside(inner: Rect, outer: Rect, slack: f32) -> bool {
        inner.x0 >= outer.x0 - slack
            && inner.y0 >= outer.y0 - slack
            && inner.x1 <= outer.x1 + slack
            && inner.y1 <= outer.y1 + slack
    }

    /// A page with `/Rotate` is drawn turned, so its characters, links and
    /// fields must be turned with it. Each fixture is `zc-links-2p.pdf` with
    /// its first page turned and a text field added around "Page two".
    fn rotated_pages_put_every_overlay_on_its_ink() {
        use crate::vector::VectorDoc;
        // The unturned page, in points.
        let (uw, uh) = (612.0, 792.0);
        for (turns, name) in [
            (1u8, "zt-rotate-90.pdf"),
            (2, "zt-rotate-180.pdf"),
            (3, "zt-rotate-270.pdf"),
        ] {
            let doc = crate::vector::pdf::PdfDoc::open(&fixture(name), None).expect(name);
            let (w, h) = doc.page_size(0).expect("page size");
            let turned = if turns % 2 == 1 { (uh, uw) } else { (uw, uh) };
            assert_eq!((w, h), turned, "{name}: the page is laid out turned");
            let img = doc.render(0, w as u32, h as u32).expect("render");

            // The characters of "Follow" sit on its ink, edge for edge.
            let layer = doc.text(0);
            let follow = layer.find("Follow")[0].clone();
            let boxed = layer
                .runs(follow)
                .into_iter()
                .reduce(|a, b| Rect {
                    x0: a.x0.min(b.x0),
                    y0: a.y0.min(b.y0),
                    x1: a.x1.max(b.x1),
                    y1: a.y1.max(b.y1),
                })
                .expect("a box for Follow");
            // Grown by less than a space, so the "m" of "me" stays out.
            let drawn = ink(&img, grown(boxed, 3.0)).expect("ink around Follow");
            let error = [
                (boxed.x0 - drawn.x0).abs(),
                (boxed.y0 - drawn.y0).abs(),
                (boxed.x1 - drawn.x1).abs(),
                (boxed.y1 - drawn.y1).abs(),
            ]
            .into_iter()
            .fold(0.0f32, f32::max);
            // Where the box was before the turn: the same corners, unturned.
            let unturn = |p: Point| match turns {
                1 => Point::new(p.y, uh - p.x),
                2 => Point::new(uw - p.x, uh - p.y),
                _ => Point::new(uw - p.y, p.x),
            };
            let old = Rect::from_corners(
                unturn(Point::new(boxed.x0, boxed.y0)),
                unturn(Point::new(boxed.x1, boxed.y1)),
            );
            let old_miss = {
                let (a, b) = (old.center(), drawn.center());
                ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt()
            };
            eprintln!(
                "{name}: Follow box {boxed:?}, ink {drawn:?}, worst edge {error:.1} pt; \
                 unturned it would miss by {old_miss:.0} pt"
            );
            assert!(error < 6.0, "{name}: {boxed:?} vs ink {drawn:?}");
            assert!(
                ink(&img, old).is_none(),
                "{name}: the unturned box has no ink"
            );

            // The link around "Follow me" and the field around "Page two"
            // hold the text they were drawn around.
            let links = doc.links();
            let link = links
                .iter()
                .find(|l| l.page == 0 && l.index == 0)
                .expect("link 0");
            assert!(
                inside(boxed, link.rect, 1.0),
                "{name}: {boxed:?} in {:?}",
                link.rect
            );
            let two = layer.find("Page two")[0].clone();
            let two_box = layer
                .runs(two)
                .into_iter()
                .reduce(|a, b| Rect {
                    x0: a.x0.min(b.x0),
                    y0: a.y0.min(b.y0),
                    x1: a.x1.max(b.x1),
                    y1: a.y1.max(b.y1),
                })
                .expect("a box for Page two");
            let fields = doc.fields();
            let field = fields
                .iter()
                .find(|f| f.page == 0 && f.name == "around")
                .expect("the field");
            assert!(
                inside(two_box, field.rect, 1.0),
                "{name}: {two_box:?} in {:?}",
                field.rect
            );
            // And the link is the turned shape: tall on a quarter turn.
            let tall = link.rect.height() > link.rect.width();
            assert_eq!(tall, turns % 2 == 1, "{name}: {:?}", link.rect);
        }
    }
}
