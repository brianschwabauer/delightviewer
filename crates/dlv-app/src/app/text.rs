//! A PDF's text: selecting and copying it, finding in the document, and the
//! password a protected file asks for before any of it.
//!
//! The text of a page comes from the vector worker on demand (`Msg::Text`),
//! once the page's raster is up. The last few pages are kept, and dropped with
//! the document.

use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dlv_doc::edit::{Point, Rect};
use dlv_doc::text::TextLayer;
use dlv_doc::DocKind;

use crate::gesture;
use crate::state::{Doc, Found};
use crate::ui;

use super::App;

/// What a protected PDF says when it is asked to change.
pub(super) const PROTECTED: &str =
    "This PDF is password-protected — it can be viewed and printed, not edited";

/// How many pages' text is kept.
const LAYERS_KEPT: usize = 4;
/// Two presses this close in time and place are a double click, three a
/// triple.
const MULTI_CLICK: Duration = Duration::from_millis(300);
const MULTI_CLICK_SLOP: f32 = 32.0;
/// How far a press on text travels before it is selecting.
const SELECT_THRESHOLD: f32 = 3.0;
/// How long typing pauses before the search runs.
pub(super) const FIND_PAUSE: Duration = Duration::from_millis(150);

/// A password try in flight: the file it is for, and whether its card was
/// closed before the answer came.
pub(super) struct Unlock {
    path: PathBuf,
    canceled: bool,
}

/// What a press on text grows the selection by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unit {
    Char,
    Word,
    Line,
}

/// Selected text: chars `start..end` of `page`'s layer. `anchor` is where it
/// was started, which a Shift+click extends from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Selection {
    pub(super) page: usize,
    pub(super) start: usize,
    pub(super) end: usize,
    anchor: usize,
}

/// A press that started on text and has not come up.
#[derive(Debug, Clone, Copy)]
struct Press {
    page: usize,
    anchor: usize,
    unit: Unit,
    from: egui::Pos2,
    moved: bool,
    /// A Shift+click: the release keeps what it made.
    extend: bool,
}

/// The selection and the presses that make it, apart from the app so it can
/// be driven with a layer and points alone.
#[derive(Debug, Default)]
pub(super) struct Selector {
    pub(super) selection: Option<Selection>,
    press: Option<Press>,
    /// A press that started off the text, to tell a click away (which drops
    /// the selection) from a pan (which keeps it).
    away: Option<egui::Pos2>,
    clicks: Option<(Instant, egui::Pos2, u8)>,
}

impl Selector {
    /// The pointer went down at `pos` on screen, `point` on `page`. True when
    /// it landed on text and so is the selection's press.
    pub(super) fn press(
        &mut self,
        layer: &TextLayer,
        page: usize,
        point: Point,
        pos: egui::Pos2,
        shift: bool,
        now: Instant,
    ) -> bool {
        let Some(i) = layer.hit(point) else {
            self.clicks = None;
            self.away = Some(pos);
            return false;
        };
        self.away = None;
        let count = match self.clicks {
            Some((at, p, n))
                if now.saturating_duration_since(at) < MULTI_CLICK
                    && (pos - p).length() < MULTI_CLICK_SLOP =>
            {
                n % 3 + 1
            }
            _ => 1,
        };
        self.clicks = Some((now, pos, count));
        if count == 1 && shift {
            if let Some(sel) = self.selection.filter(|s| s.page == page) {
                let (a, b) = (sel.anchor.min(i), sel.anchor.max(i));
                self.selection = Some(Selection {
                    page,
                    start: a,
                    end: b + 1,
                    anchor: sel.anchor,
                });
                self.press = Some(Press {
                    page,
                    anchor: sel.anchor,
                    unit: Unit::Char,
                    from: pos,
                    moved: true,
                    extend: true,
                });
                return true;
            }
        }
        let unit = match count {
            2 => Unit::Word,
            3 => Unit::Line,
            _ => Unit::Char,
        };
        if unit != Unit::Char {
            let r = span(layer, i, unit);
            self.selection = Some(Selection {
                page,
                start: r.start,
                end: r.end,
                anchor: i,
            });
        }
        self.press = Some(Press {
            page,
            anchor: i,
            unit,
            from: pos,
            moved: false,
            extend: false,
        });
        true
    }

    /// The pointer, still down, is at `pos`, over `point`.
    pub(super) fn drag(&mut self, layer: &TextLayer, point: Point, pos: egui::Pos2) {
        let Some(press) = &mut self.press else { return };
        if !press.moved && (pos - press.from).length() >= SELECT_THRESHOLD {
            press.moved = true;
        }
        if !press.moved {
            return;
        }
        let Some(j) = layer.nearest(point) else {
            return;
        };
        let (a, b) = (
            span(layer, press.anchor, press.unit),
            span(layer, j, press.unit),
        );
        self.selection = Some(Selection {
            page: press.page,
            start: a.start.min(b.start),
            end: a.end.max(b.end),
            anchor: press.anchor,
        });
    }

    /// The pointer came up at `pos`. A click on text, and a click away from
    /// it, drop the selection.
    pub(super) fn release(&mut self, pos: egui::Pos2) {
        if let Some(press) = self.press.take() {
            if !press.moved && press.unit == Unit::Char && !press.extend {
                self.selection = None;
            }
        }
        if let Some(from) = self.away.take() {
            if (pos - from).length() < gesture::DRAG_THRESHOLD {
                self.selection = None;
            }
        }
    }

    pub(super) fn pressing(&self) -> bool {
        self.press.is_some()
    }

    /// Forget any press in progress, keeping the selection.
    fn abandon(&mut self) {
        self.press = None;
        self.away = None;
    }

    pub(super) fn clear(&mut self) {
        self.selection = None;
        self.abandon();
    }

    pub(super) fn select_all(&mut self, layer: &TextLayer, page: usize) {
        self.abandon();
        self.selection = (!layer.is_empty()).then_some(Selection {
            page,
            start: 0,
            end: layer.len(),
            anchor: 0,
        });
    }
}

/// The chars a press on `i` takes in, by `unit`.
fn span(layer: &TextLayer, i: usize, unit: Unit) -> Range<usize> {
    let r = match unit {
        Unit::Char => i..i + 1,
        Unit::Word => layer.word_at(i),
        Unit::Line => layer.line_at(i),
    };
    if r.is_empty() {
        i..i + 1
    } else {
        r
    }
}

/// The text side of the open PDF: its pages' layers and the selection.
#[derive(Default)]
pub(super) struct TextState {
    path: Option<PathBuf>,
    layers: VecDeque<(usize, Arc<TextLayer>)>,
    asked: Vec<usize>,
    pub(super) select: Selector,
    /// Is the pointer over text this frame?
    pub(super) hot: bool,
    /// The page the selection belongs to; a turn drops it.
    page: Option<usize>,
    /// Searches asked for so far, so a late answer can be told apart.
    find_seq: u64,
}

impl TextState {
    pub(super) fn layer(&self, page: usize) -> Option<Arc<TextLayer>> {
        self.layers
            .iter()
            .find(|(p, _)| *p == page)
            .map(|(_, l)| l.clone())
    }

    /// Drop the document's text and the selection.
    pub(super) fn forget(&mut self) {
        self.path = None;
        self.layers.clear();
        self.asked.clear();
        self.select.clear();
        self.page = None;
    }
}

/// The find card's state.
pub(super) struct Find {
    pub(super) query: String,
    pub(super) fresh: bool,
    /// Did the field have the keyboard last frame?
    pub(super) focused: bool,
    /// The query as last seen, to notice typing.
    seen: String,
    /// When the query last changed, while its search waits to start.
    typed_at: Option<Instant>,
    /// The query of the search running or finished, if one started.
    searched: Option<String>,
    seq: u64,
    /// Matches by page, each one box per line it covers. Only pages with any.
    pages: BTreeMap<usize, Vec<Vec<Rect>>>,
    /// The worker said the search is over.
    ended: bool,
    /// Did any page that answered have text?
    any_text: bool,
    /// The match Enter last went to: page, and index on it.
    pub(super) current: Option<(usize, usize)>,
    /// A step asked for by the field or a button, made by the next tick.
    step: Option<i32>,
    /// A match to bring into view once its page is up.
    reveal: Option<(usize, Rect)>,
    pub(super) hovers: ui::hover::Hovers<ui::find::Hit>,
    hot: Option<ui::find::Hit>,
    press: Option<ui::find::Hit>,
}

impl Find {
    fn new() -> Find {
        Find {
            query: String::new(),
            fresh: true,
            focused: false,
            seen: String::new(),
            typed_at: None,
            searched: None,
            seq: 0,
            pages: BTreeMap::new(),
            ended: false,
            any_text: false,
            current: None,
            step: None,
            reveal: None,
            hovers: ui::hover::Hovers::new(),
            hot: None,
            press: None,
        }
    }

    fn total(&self) -> usize {
        self.pages.values().map(Vec::len).sum()
    }

    fn done(&self) -> bool {
        self.searched.is_some() && self.ended
    }

    /// Matches per page.
    fn counts(&self) -> BTreeMap<usize, usize> {
        self.pages.iter().map(|(p, m)| (*p, m.len())).collect()
    }

    /// The count: the total, or `3 / 17` once Enter has gone to a match.
    pub(super) fn count_label(&self) -> String {
        if self.searched.is_none() {
            return String::new();
        }
        let total = self.total();
        match self.current {
            Some((page, i)) => {
                let before: usize = self.pages.range(..page).map(|(_, m)| m.len()).sum();
                format!("{} / {total}", before + i + 1)
            }
            None if total > 0 => total.to_string(),
            None => String::new(),
        }
    }

    /// The line under the controls, once a search has finished with nothing.
    pub(super) fn note(&self) -> Option<&'static str> {
        if !self.done() || self.total() > 0 {
            return None;
        }
        Some(match self.any_text {
            true => "No results",
            false => "This PDF has no text",
        })
    }

    /// The boxes of the match `(page, i)`, merged into one.
    fn match_rect(&self, page: usize, i: usize) -> Option<Rect> {
        self.pages
            .get(&page)?
            .get(i)?
            .iter()
            .copied()
            .reduce(|a, b| Rect {
                x0: a.x0.min(b.x0),
                y0: a.y0.min(b.y0),
                x1: a.x1.max(b.x1),
                y1: a.y1.max(b.y1),
            })
    }
}

/// The match after (`dir` > 0) or before `current`, wrapping round the
/// document. With nothing current it is the first match from `on_page`
/// onward, or the last one up to it going back. `counts` is matches per page.
pub(super) fn step_match(
    counts: &BTreeMap<usize, usize>,
    current: Option<(usize, usize)>,
    on_page: usize,
    dir: i32,
) -> Option<(usize, usize)> {
    let first = || counts.iter().find(|(_, n)| **n > 0).map(|(p, _)| (*p, 0));
    let last = || {
        counts
            .iter()
            .rev()
            .find(|(_, n)| **n > 0)
            .map(|(p, n)| (*p, n - 1))
    };
    let after = |page: usize| {
        counts
            .range(page..)
            .find(|(_, n)| **n > 0)
            .map(|(p, _)| (*p, 0))
    };
    let before = |page: usize| {
        counts
            .range(..=page)
            .rev()
            .find(|(_, n)| **n > 0)
            .map(|(p, n)| (*p, n - 1))
    };
    match (current, dir > 0) {
        (Some((p, i)), true) => match counts.get(&p) {
            Some(n) if i + 1 < *n => Some((p, i + 1)),
            _ => after(p + 1).or_else(first),
        },
        (Some((p, i)), false) => match i {
            0 => p.checked_sub(1).and_then(before).or_else(last),
            _ => Some((p, i - 1)),
        },
        (None, true) => after(on_page).or_else(first),
        (None, false) => before(on_page).or_else(last),
    }
}

/// The pan that brings `target` inside `view`, moving as little as it can.
/// Zero on an axis where it is already in.
fn least_pan(target: egui::Rect, view: egui::Rect) -> egui::Vec2 {
    let axis = |lo: f32, hi: f32, vlo: f32, vhi: f32| {
        if hi - lo > vhi - vlo || lo < vlo {
            vlo - lo
        } else if hi > vhi {
            vhi - hi
        } else {
            0.0
        }
    };
    egui::vec2(
        axis(target.left(), target.right(), view.left(), view.right()),
        axis(target.top(), target.bottom(), view.top(), view.bottom()),
    )
}

/// Selected text, over the page: the accent at 38%, premultiplied.
const SELECTED: egui::Color32 = egui::Color32::from_rgba_premultiplied(46, 62, 94, 97);
/// Find's matches in yellow at 30%, and the one Enter went to in orange at
/// 60%, premultiplied.
const MATCH: egui::Color32 = egui::Color32::from_rgba_premultiplied(67, 52, 31, 77);
const MATCH_CURRENT: egui::Color32 = egui::Color32::from_rgba_premultiplied(153, 95, 60, 153);

impl App {
    /// Is a PDF open in view mode? Selection and find live only there.
    pub(super) fn reading_pdf(&self) -> bool {
        !self.edit_mode
            && self
                .vector
                .as_ref()
                .is_some_and(|v| v.info.kind == DocKind::Pdf)
    }

    /// Did the open of the document on screen need a password?
    pub(super) fn is_protected(&self) -> bool {
        self.has_file()
            && matches!(
                self.library.get(&self.path()),
                Some(Doc::Vector(info)) if info.protected
            )
    }

    /// Refuse an edit on a protected PDF: the toast, and true.
    pub(super) fn refuse_protected(&mut self) -> bool {
        if !self.is_protected() {
            return false;
        }
        self.toasts.notify(PROTECTED, false);
        true
    }

    /// One frame of the text side: keep the layers to the document, drop the
    /// selection on a page turn, ask for the page's text once its raster is
    /// up, and run find.
    pub(super) fn tick_text(&mut self, area: egui::Rect, input: &gesture::Input) {
        let Some((path, page, shown)) = self
            .vector
            .as_ref()
            .filter(|v| v.info.kind == DocKind::Pdf)
            .map(|v| (v.path.clone(), v.page, v.peek(v.page).is_some()))
        else {
            if self.page_text.path.is_some() {
                self.page_text.forget();
            }
            // Between one PDF and the next (an overwrite, the arrows) the
            // card waits for the document; anything else closes it.
            if !self.pdf_coming() {
                self.close_find();
            }
            return;
        };
        if self.edit_mode {
            self.page_text.select.clear();
            self.close_find();
            return;
        }
        // Another document, or the same one read again: its text is new,
        // and a search that was up runs again on it.
        if self.page_text.path.as_deref() != Some(path.as_path()) {
            self.page_text.forget();
            self.page_text.path = Some(path.clone());
            self.restart_find(input.now);
        }
        if self.page_text.page != Some(page) {
            self.page_text.select.clear();
            self.page_text.page = Some(page);
        }
        if shown && self.page_text.layer(page).is_none() && !self.page_text.asked.contains(&page) {
            self.page_text.asked.push(page);
            self.library.text_layer(&path, page);
        }
        self.tick_find(&path, area, input);
    }

    /// A page's text, from the worker.
    pub(super) fn text_arrived(&mut self, path: &Path, page: usize, layer: Arc<TextLayer>) {
        let state = &mut self.page_text;
        if state.path.as_deref() != Some(path) {
            return;
        }
        state.asked.retain(|p| *p != page);
        state.layers.retain(|(p, _)| *p != page);
        state.layers.push_front((page, layer));
        state.layers.truncate(LAYERS_KEPT);
    }

    /// The document was read again in place: its text and the selection go.
    /// The next tick sees a new document and runs a search that was up again.
    pub(super) fn text_reloaded(&mut self) {
        self.page_text.forget();
    }

    /// Is a PDF on its way for the file on screen: loading, or loaded and
    /// not yet taken up?
    fn pdf_coming(&self) -> bool {
        if !self.has_file() || self.error.is_some() {
            return false;
        }
        match self.library.get(&self.path()) {
            None => true,
            Some(Doc::Vector(info)) => info.kind == DocKind::Pdf,
            Some(_) => false,
        }
    }

    /// The text layer's share of the pointer: the I-beam over text, and a
    /// press on it selecting. A press anywhere else is left to the layers
    /// below. True while it holds a press.
    ///
    /// A press that started on text owns the pointer until it comes up,
    /// whatever it is dragged across: the frame keeps every other layer out
    /// while [`Selector::pressing`] holds.
    pub(super) fn text_pointer(
        &mut self,
        area: egui::Rect,
        input: &gesture::Input,
        scripted: Option<crate::edit::Pointer>,
        taken: bool,
    ) -> bool {
        self.page_text.hot = false;
        let held = self.page_text.select.pressing();
        if (taken && !held)
            || !self.reading_pdf()
            || (!held
                && (self.field_choices.is_some()
                    || self.field_hot.is_some()
                    || self.field_entry.is_some()))
        {
            self.page_text.select.abandon();
            return false;
        }
        let pointer = scripted.unwrap_or(crate::edit::Pointer {
            pos: input
                .pointer
                .map(|p| area.center() + egui::vec2(p.x, p.y))
                .or(self.synth_rest),
            down: input.pointer_down,
            pressed: input.pointer_pressed,
            released: input.pointer_released,
            double: input.pointer_double,
            shift: input.shift,
        });
        // A press whose release was never seen (it came up off the window,
        // or while a card had the pointer) is over.
        if held && !pointer.down && !pointer.released {
            self.page_text.select.abandon();
            return false;
        }
        let Some(pos) = pointer.pos else { return held };
        let Some(mapping) = self.field_mapping(area, input.now) else {
            return held;
        };
        let Some(page) = self.vector.as_ref().map(|v| v.page) else {
            return held;
        };
        let Some(layer) = self.page_text.layer(page) else {
            return held;
        };
        let point = mapping.to_image(pos);
        let select = &mut self.page_text.select;
        let mut took = select.pressing();
        if pointer.pressed {
            took = select.press(&layer, page, point, pos, pointer.shift, input.now);
        }
        if pointer.down && select.pressing() {
            select.drag(&layer, point, pos);
        }
        if pointer.released {
            select.release(pos);
        }
        let over = layer.hit(point).is_some();
        self.page_text.hot = over;
        if (over || took) && self.cursor.is_none() {
            self.cursor = Some(egui::CursorIcon::Text);
        }
        took
    }

    /// The selection and find's matches on the page, over the page and under
    /// the chrome.
    pub(super) fn draw_text_marks(&self, painter: &egui::Painter, area: egui::Rect, now: Instant) {
        if !self.reading_pdf() {
            return;
        }
        let (Some(mapping), Some(view)) = (self.field_mapping(area, now), &self.vector) else {
            return;
        };
        let page = view.page;
        let fill = |r: Rect, color: egui::Color32| {
            painter.rect_filled(mapping.rect_to_screen(r), 2, color);
        };
        if let Some(find) = &self.find {
            for (i, runs) in find.pages.get(&page).into_iter().flatten().enumerate() {
                let color = match find.current == Some((page, i)) {
                    true => MATCH_CURRENT,
                    false => MATCH,
                };
                for r in runs {
                    fill(*r, color);
                }
            }
        }
        let Some(sel) = self.page_text.select.selection.filter(|s| s.page == page) else {
            return;
        };
        if let Some(layer) = self.page_text.layer(page) {
            for r in layer.runs(sel.start..sel.end) {
                fill(r, SELECTED);
            }
        }
    }

    /// The selected text as it is copied, if there is any.
    pub(super) fn selected_text(&self) -> Option<String> {
        let sel = self.page_text.select.selection?;
        let layer = self.page_text.layer(sel.page)?;
        Some(layer.text(sel.start..sel.end)).filter(|t| !t.is_empty())
    }

    /// Ctrl+C on a PDF: the selection onto the clipboard, or what Ctrl+C does
    /// everywhere else when nothing is selected.
    pub(super) fn copy_text(&mut self) {
        let text = self.reading_pdf().then(|| self.selected_text()).flatten();
        let Some(text) = text else {
            self.copy_quit();
            return;
        };
        let result = crate::fileops::copy_text(&text);
        let message = match result.is_error() {
            true => result.message().to_string(),
            false => "Copied".to_string(),
        };
        self.toasts.notify(message, result.is_error());
    }

    /// Ctrl+A on a PDF: all the text on the page.
    pub(super) fn select_all(&mut self) {
        if !self.reading_pdf() {
            return;
        }
        let Some(page) = self.vector.as_ref().map(|v| v.page) else {
            return;
        };
        if let Some(layer) = self.page_text.layer(page) {
            self.page_text.select.select_all(&layer, page);
        }
    }

    // ── Find ────────────────────────────────────────────────────────────────

    /// Ctrl+F or `/`: open the card, or give it the keyboard back.
    pub(super) fn open_find(&mut self) {
        if !self.reading_pdf() {
            return;
        }
        match &mut self.find {
            Some(find) => find.fresh = true,
            None => self.find = Some(Find::new()),
        }
    }

    pub(super) fn close_find(&mut self) {
        if self.find.take().is_some() {
            self.library.stop_search();
        }
    }

    /// Esc from the field: the selection first, then the card.
    fn find_escape(&mut self) {
        if self.page_text.select.selection.is_some() {
            self.page_text.select.clear();
        } else {
            self.close_find();
        }
    }

    /// One page searched, from the worker.
    pub(super) fn found(&mut self, found: Found) {
        let here = self.vector.as_ref().map(|v| v.path.as_path()) == Some(found.path.as_path());
        let Some(find) = self.find.as_mut().filter(|f| f.seq == found.seq) else {
            return;
        };
        if !here {
            return;
        }
        find.any_text |= found.has_text;
        if !found.matches.is_empty() {
            find.pages.insert(found.page, found.matches);
        }
    }

    /// The worker finished a search, for whatever reason.
    pub(super) fn search_done(&mut self, path: &Path, seq: u64) {
        let here = self.vector.as_ref().map(|v| v.path.as_path()) == Some(path);
        if let Some(find) = self.find.as_mut().filter(|f| f.seq == seq && here) {
            find.ended = true;
        }
    }

    /// Run the current query again, now, against the document as it is.
    fn restart_find(&mut self, now: Instant) {
        if let Some(find) = &mut self.find {
            find.seen = find.query.clone();
            find.typed_at = Some(now.checked_sub(FIND_PAUSE).unwrap_or(now));
        }
    }

    fn tick_find(&mut self, path: &Path, area: egui::Rect, input: &gesture::Input) {
        let Some(find) = &mut self.find else { return };
        if find.query != find.seen {
            find.seen = find.query.clone();
            find.typed_at = Some(input.now);
        }
        if find
            .typed_at
            .is_some_and(|at| input.now.saturating_duration_since(at) >= FIND_PAUSE)
        {
            find.typed_at = None;
            self.page_text.find_seq += 1;
            let seq = self.page_text.find_seq;
            find.seq = seq;
            find.pages.clear();
            find.ended = false;
            find.any_text = false;
            find.current = None;
            find.reveal = None;
            // Spaces alone would only find the ones pdfium makes up.
            if find.query.trim().is_empty() {
                find.searched = None;
                self.library.stop_search();
            } else {
                find.searched = Some(find.query.clone());
                self.library.search(path, &find.query, seq);
            }
        }
        if let Some(dir) = self.find.as_mut().and_then(|f| f.step.take()) {
            self.find_step(dir, input);
        }
        self.reveal_match(area, input);
    }

    /// Go to the next match (`dir` > 0) or the previous one, turning the page
    /// when it is on another.
    fn find_step(&mut self, dir: i32, input: &gesture::Input) {
        let Some(on_page) = self.vector.as_ref().map(|v| v.page) else {
            return;
        };
        let Some(find) = &mut self.find else { return };
        let Some((page, i)) = step_match(&find.counts(), find.current, on_page, dir) else {
            // Typed and Enter pressed before anything is known: the step
            // waits for the first match, or for the search to end empty.
            if find.typed_at.is_some() || (find.searched.is_some() && !find.done()) {
                find.step = Some(dir);
            }
            return;
        };
        find.current = Some((page, i));
        find.reveal = find.match_rect(page, i).map(|r| (page, r));
        if page != on_page {
            self.jump_to_page(page, input);
        }
    }

    /// Bring the current match into view once its page is up: when the page
    /// is zoomed and the match is off screen, pan the least distance that
    /// shows it.
    fn reveal_match(&mut self, area: egui::Rect, input: &gesture::Input) {
        let Some((page, rect)) = self.find.as_ref().and_then(|f| f.reveal) else {
            return;
        };
        let on_page = self.vector.as_ref().map(|v| v.page);
        if on_page != Some(page) || self.page_turned.is_some() {
            return;
        }
        if let Some(find) = &mut self.find {
            find.reveal = None;
        }
        if !self.gestures.is_zoomed() {
            return;
        }
        let Some(mapping) = self.field_mapping(area, input.now) else {
            return;
        };
        let shift = least_pan(mapping.rect_to_screen(rect), area.shrink(ui::MARGIN * 2.0));
        if shift == egui::Vec2::ZERO {
            return;
        }
        let view = self.gestures.view();
        let fitted = gesture::fit_size(input.content, input.viewport);
        let pan = gesture::clamp_pan(
            view.pan + gesture::Vec2::new(shift.x, shift.y),
            fitted,
            input.viewport,
            view.scale,
        );
        self.gestures.animate_to(
            gesture::View {
                scale: view.scale,
                pan,
            },
            input.now,
        );
    }

    /// The top of the find card: under the info bar when that is up.
    fn find_top(&self, area: egui::Rect) -> f32 {
        let bar = match self.info_bar_visible() {
            true => ui::info::HEIGHT,
            false => 0.0,
        };
        area.top() + ui::MARGIN + bar
    }

    fn find_layout(&self, painter: &egui::Painter, area: egui::Rect) -> Option<ui::find::Layout> {
        let find = self.find.as_ref()?;
        Some(ui::find::layout(
            painter,
            area,
            self.find_top(area),
            &find.count_label(),
            find.note().is_some(),
        ))
    }

    /// The zoom readout's top edge: in its corner, or with the find card in
    /// that corner, under the card with the gap the card keeps to the edge.
    pub(super) fn zoom_top(&self, painter: &egui::Painter, area: egui::Rect, bar_up: bool) -> f32 {
        match self.find_layout(painter, area) {
            Some(layout) => layout.card.bottom() + ui::MARGIN,
            None => ui::info::zoom_top(area, bar_up),
        }
    }

    /// The card's share of the pointer: its buttons, and every press on it so
    /// nothing under it pans or selects. True when it took the pointer.
    pub(super) fn find_pointer(&mut self, area: egui::Rect, input: &gesture::Input) -> bool {
        let Some(painter) = self
            .egui_ctx()
            .map(|ctx| ctx.layer_painter(egui::LayerId::background()))
        else {
            return false;
        };
        let Some(layout) = self.find_layout(&painter, area) else {
            return false;
        };
        let pos = input
            .pointer
            .map(|p| area.center() + egui::vec2(p.x, p.y))
            .or(self.synth_rest);
        let Some(find) = &mut self.find else {
            return false;
        };
        let over = pos.is_some_and(|p| layout.card.contains(p));
        let hot = pos.and_then(|p| ui::find::hit(&layout, p));
        find.hot = hot;
        if input.pointer_pressed {
            find.press = if over { hot } else { None };
        }
        let mut action = None;
        if input.pointer_released {
            if let Some(press) = find.press.take() {
                if Some(press) == hot {
                    action = Some(press);
                }
            }
        }
        let pressed = find.press.filter(|_| input.pointer_down);
        find.hovers.tick(hot, pressed, pos, input.now);
        if over {
            self.cursor = Some(match hot {
                Some(_) => egui::CursorIcon::PointingHand,
                None if pos.is_some_and(|p| layout.field.contains(p)) => egui::CursorIcon::Text,
                None => egui::CursorIcon::Default,
            });
        }
        match action {
            Some(ui::find::Hit::Prev) => self.find_step(-1, input),
            Some(ui::find::Hit::Next) => self.find_step(1, input),
            Some(ui::find::Hit::Close) => self.close_find(),
            None => {}
        }
        over || pressed.is_some()
    }

    /// The card and its field.
    pub(super) fn draw_find(&mut self, ui: &mut egui::Ui, area: egui::Rect) {
        let painter = ui.painter().clone();
        let Some(layout) = self.find_layout(&painter, area) else {
            return;
        };
        let typed = {
            let Some(find) = &mut self.find else { return };
            ui::find::draw(
                &painter,
                &layout,
                &find.count_label(),
                find.note(),
                find.focused,
                &find.hovers,
            );
            let (typed, focused) =
                ui::find::field(ui, layout.field, &mut find.query, &mut find.fresh);
            find.focused = focused;
            typed
        };
        ui::find::tooltips(ui.ctx(), &layout);
        match typed {
            ui::find::Typed::Open => {}
            ui::find::Typed::Next | ui::find::Typed::Prev => {
                if let Some(find) = &mut self.find {
                    find.step = Some(if typed == ui::find::Typed::Next {
                        1
                    } else {
                        -1
                    });
                    // Enter right after typing searches now rather than after
                    // the pause.
                    if find.typed_at.is_some() {
                        find.typed_at = Some(Instant::now() - FIND_PAUSE);
                    }
                }
            }
            ui::find::Typed::Escape => self.find_escape(),
        }
    }

    /// When the search waiting on a pause in typing should start.
    pub(super) fn find_deadline(&self) -> Option<Instant> {
        self.find
            .as_ref()
            .and_then(|f| f.typed_at)
            .map(|at| at + FIND_PAUSE)
    }

    // ── Passwords ───────────────────────────────────────────────────────────

    /// A protected PDF did not open: ask for the password, or say the one
    /// just tried was wrong. The answer to a try whose card was closed
    /// changes nothing on screen.
    pub(super) fn locked(&mut self, path: PathBuf) {
        let answered = self.try_answered(&path);
        match &mut self.password {
            Some(card) if card.path == path => {
                if card.trying {
                    card.trying = false;
                    card.wrong = true;
                    card.text.clear();
                    card.fresh = true;
                }
            }
            _ if answered == Some(true) => {}
            _ => self.password = Some(ui::password::Card::new(path)),
        }
    }

    /// The try for `path`, if one was in flight, is over: whether its card
    /// was closed before the answer came.
    pub(super) fn try_answered(&mut self, path: &Path) -> Option<bool> {
        let canceled = self
            .unlocking
            .as_ref()
            .filter(|u| u.path == path)
            .map(|u| u.canceled)?;
        self.unlocking = None;
        Some(canceled)
    }

    /// A protected PDF opened. True when it answers a try whose card was
    /// closed: the document is dropped and the file stays locked, so the
    /// screen does not change.
    pub(super) fn unlocked(&mut self, path: &Path) -> bool {
        if self.try_answered(path) != Some(true) {
            return false;
        }
        self.library.relock(path);
        true
    }

    /// A file failed to open for a reason other than its password. If a try
    /// was in flight for it, the try is over: its card closes and the
    /// password it sent is forgotten. True when that try had been canceled,
    /// so the error is not shown.
    pub(super) fn unlock_failed(&mut self, path: &Path) -> bool {
        let Some(canceled) = self.try_answered(path) else {
            return false;
        };
        self.library.forget_password(path);
        if self.password.as_ref().is_some_and(|c| c.path == path) {
            self.password = None;
        }
        canceled
    }

    /// Put the card away (Cancel or Esc). A try still in flight is canceled:
    /// its answer will change nothing on screen.
    fn close_password(&mut self) {
        let Some(card) = self.password.take() else {
            return;
        };
        if let Some(u) = self.unlocking.as_mut().filter(|u| u.path == card.path) {
            u.canceled = true;
        }
    }

    /// Enter on the error view of a locked file: the card again.
    pub(super) fn reopen_password(&mut self) -> bool {
        if self.password.is_some() || !self.has_file() {
            return false;
        }
        let path = self.path();
        let asking = self.error == Some(dlv_doc::DocError::Password.to_string());
        if !asking && !self.library.is_locked(&path) {
            return false;
        }
        self.password = Some(ui::password::Card::new(path));
        true
    }

    /// Hand what was typed to the library, which opens the file with it.
    ///
    /// A password with a NUL byte in it is wrong without being tried: pdfium
    /// takes a C string, and it never leaves the card.
    fn submit_password(&mut self) {
        let Some(card) = &mut self.password else {
            return;
        };
        if card.text.is_empty() || card.trying {
            return;
        }
        let password = std::mem::take(&mut card.text);
        if password.contains('\0') {
            card.wrong = true;
            card.fresh = true;
            return;
        }
        card.trying = true;
        card.wrong = false;
        let path = card.path.clone();
        self.unlocking = Some(Unlock {
            path: path.clone(),
            canceled: false,
        });
        self.library.unlock(&path, password);
    }

    /// The arrows still walk the folder with the card up; everything else
    /// goes to its field.
    pub(super) fn route_password(
        &mut self,
        ctx: &egui::Context,
    ) -> Vec<(crate::command::Command, bool, crate::keymap::Mods)> {
        use crate::command::Command;
        let mut out = Vec::new();
        for (key, cmd) in [
            (egui::Key::ArrowLeft, Command::PrevSibling),
            (egui::Key::ArrowRight, Command::NextSibling),
        ] {
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key)) {
                out.push((cmd, false, crate::keymap::Mods::NONE));
            }
        }
        out
    }

    /// The card's buttons. True when the pointer is on the card.
    pub(super) fn password_pointer(&mut self, area: egui::Rect, input: &gesture::Input) -> bool {
        let pos = input.pointer.map(|p| area.center() + egui::vec2(p.x, p.y));
        let layout = ui::password::layout(area);
        let Some(card) = &mut self.password else {
            return false;
        };
        let hot = pos.and_then(|p| ui::password::hit(&layout, p));
        card.hot = hot;
        if input.pointer_pressed {
            card.press = hot;
        }
        let mut action = None;
        if input.pointer_released {
            if let Some(press) = card.press.take() {
                if Some(press) == hot {
                    action = Some(press);
                }
            }
        }
        let pressed = card.press.filter(|_| input.pointer_down);
        card.hovers.tick(hot, pressed, pos, input.now);
        if hot.is_some() {
            self.cursor = Some(egui::CursorIcon::PointingHand);
        }
        match action {
            Some(ui::password::Hit::Open) => self.submit_password(),
            Some(ui::password::Hit::Cancel) => self.close_password(),
            None => {}
        }
        pos.is_some_and(|p| layout.card.contains(p))
    }

    pub(super) fn draw_password(&mut self, ui: &mut egui::Ui, area: egui::Rect) {
        let Some(card) = &mut self.password else {
            return;
        };
        match ui::password::draw(ui, area, card) {
            ui::password::Outcome::Pending => {}
            ui::password::Outcome::Cancel => self.close_password(),
            ui::password::Outcome::Submit => self.submit_password(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dlv_doc::text::TextChar;
    use std::sync::Mutex;

    /// Lines of 10×12 chars, 20 apart, with pdfium's `\r\n` between them.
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
            for (col, ch) in line.chars().enumerate() {
                let (x, y) = (col as f32 * 10.0, row as f32 * 20.0);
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

    /// The page point at the middle of char `col` on line `row`, and the
    /// screen point drawn there (the tests' screen is the page, offset).
    fn at(col: f32, row: f32) -> (Point, egui::Pos2) {
        let p = Point::new(col * 10.0 + 5.0, row * 20.0 + 6.0);
        (p, egui::pos2(p.x + 100.0, p.y + 100.0))
    }

    fn selected(s: &Selector, l: &TextLayer) -> Option<String> {
        s.selection.map(|sel| l.text(sel.start..sel.end))
    }

    #[test]
    fn a_drag_from_a_char_selects_to_the_char_under_the_pointer_across_lines() {
        let l = layer(&["hello world", "second line"]);
        let mut s = Selector::default();
        let t = Instant::now();
        let (p, pos) = at(6.0, 0.0);
        assert!(s.press(&l, 0, p, pos, false, t), "a press on text is taken");
        // Not yet a selection: a press is not a drag.
        assert_eq!(s.selection, None);
        let (p2, pos2) = at(5.0, 1.0);
        s.drag(&l, p2, pos2);
        s.release(pos2);
        assert_eq!(selected(&s, &l).as_deref(), Some("world\nsecond"));
        // Highlighted as one box per line.
        let sel = s.selection.expect("a selection");
        assert_eq!(l.runs(sel.start..sel.end).len(), 2);
        // Backwards is the same, in reading order.
        let mut b = Selector::default();
        assert!(b.press(&l, 0, p2, pos2, false, t));
        b.drag(&l, p, pos);
        assert_eq!(selected(&b, &l).as_deref(), Some("world\nsecond"));
    }

    #[test]
    fn a_press_off_the_text_is_not_taken_and_a_click_away_drops_the_selection() {
        let l = layer(&["hello world"]);
        let mut s = Selector::default();
        let t = Instant::now();
        let (p, pos) = at(0.0, 0.0);
        s.press(&l, 0, p, pos, false, t);
        s.drag(&l, at(4.0, 0.0).0, at(4.0, 0.0).1);
        s.release(at(4.0, 0.0).1);
        assert_eq!(selected(&s, &l).as_deref(), Some("hello"));
        // A drag that starts off the text is a pan: not taken, and the
        // selection stays.
        let off = (Point::new(300.0, 300.0), egui::pos2(400.0, 400.0));
        assert!(!s.press(&l, 0, off.0, off.1, false, t + Duration::from_secs(1)));
        s.release(off.1 + egui::vec2(80.0, 0.0));
        assert!(s.selection.is_some(), "a pan keeps the selection");
        // A click off the text drops it.
        assert!(!s.press(&l, 0, off.0, off.1, false, t + Duration::from_secs(2)));
        s.release(off.1);
        assert_eq!(s.selection, None);
    }

    #[test]
    fn double_click_selects_the_word_triple_the_line_and_shift_extends() {
        let l = layer(&["the quick fox", "next"]);
        let mut s = Selector::default();
        let t = Instant::now();
        let (p, pos) = at(5.0, 0.0);
        s.press(&l, 0, p, pos, false, t);
        s.release(pos);
        assert_eq!(s.selection, None, "a single click selects nothing");
        s.press(&l, 0, p, pos, false, t + Duration::from_millis(120));
        s.release(pos);
        assert_eq!(selected(&s, &l).as_deref(), Some("quick"));
        s.press(&l, 0, p, pos, false, t + Duration::from_millis(240));
        s.release(pos);
        assert_eq!(selected(&s, &l).as_deref(), Some("the quick fox"));
        // Shift+click from a fresh anchor extends to the clicked char.
        let mut e = Selector::default();
        let (a, apos) = at(0.0, 0.0);
        e.press(&l, 0, a, apos, false, t);
        e.drag(&l, at(2.0, 0.0).0, at(2.0, 0.0).1);
        e.release(at(2.0, 0.0).1);
        assert_eq!(selected(&e, &l).as_deref(), Some("the"));
        let (b, bpos) = at(2.0, 1.0);
        assert!(e.press(&l, 0, b, bpos, true, t + Duration::from_secs(1)));
        e.release(bpos);
        assert_eq!(selected(&e, &l).as_deref(), Some("the quick fox\nnex"));
        // Too slow is two single clicks.
        let mut slow = Selector::default();
        slow.press(&l, 0, p, pos, false, t);
        slow.release(pos);
        slow.press(&l, 0, p, pos, false, t + Duration::from_millis(500));
        slow.release(pos);
        assert_eq!(slow.selection, None);
    }

    #[test]
    fn select_all_takes_the_page_and_copies_without_a_trailing_newline() {
        let l = layer(&["one", "two", ""]);
        let mut s = Selector::default();
        s.select_all(&l, 3);
        let sel = s.selection.expect("all");
        assert_eq!(sel.page, 3);
        assert_eq!(l.text(sel.start..sel.end), "one\ntwo");
        s.select_all(&layer(&[]), 0);
        assert_eq!(s.selection, None, "an empty page has nothing to select");
    }

    #[test]
    fn find_steps_wrap_round_the_document_from_the_page_on_screen() {
        let counts: BTreeMap<usize, usize> = [(0, 2), (2, 1), (5, 3)].into_iter().collect();
        // From page 1 with nothing current, forward is page 2's match.
        assert_eq!(step_match(&counts, None, 1, 1), Some((2, 0)));
        // …and backward is page 0's last.
        assert_eq!(step_match(&counts, None, 1, -1), Some((0, 1)));
        // From the page on screen itself.
        assert_eq!(step_match(&counts, None, 5, 1), Some((5, 0)));
        // Through a page, then onto the next, then round the end.
        assert_eq!(step_match(&counts, Some((5, 1)), 5, 1), Some((5, 2)));
        assert_eq!(step_match(&counts, Some((5, 2)), 5, 1), Some((0, 0)));
        assert_eq!(step_match(&counts, Some((0, 0)), 0, -1), Some((5, 2)));
        assert_eq!(step_match(&counts, Some((2, 0)), 2, -1), Some((0, 1)));
        // Past the last page with nothing current wraps to the first.
        assert_eq!(step_match(&counts, None, 7, 1), Some((0, 0)));
        assert_eq!(step_match(&BTreeMap::new(), None, 0, 1), None);
    }

    #[test]
    fn the_count_reads_total_then_position_and_the_note_waits_for_the_end() {
        let mut f = Find::new();
        assert_eq!(f.count_label(), "");
        f.searched = Some("fox".into());
        f.pages.insert(0, vec![vec![Rect::default()]; 2]);
        f.any_text = true;
        assert_eq!(f.count_label(), "2");
        assert_eq!(f.note(), None, "not finished yet");
        f.pages.insert(2, vec![vec![Rect::default()]; 3]);
        f.current = Some((2, 1));
        assert_eq!(f.count_label(), "4 / 5");
        let mut none = Find::new();
        none.searched = Some("zebra".into());
        assert_eq!(none.note(), None, "the worker has not said it is over");
        none.ended = true;
        none.any_text = true;
        assert_eq!(none.note(), Some("No results"));
        none.any_text = false;
        assert_eq!(none.note(), Some("This PDF has no text"));
    }

    fn input() -> crate::gesture::Input {
        use crate::gesture::Vec2;
        crate::gesture::Input {
            viewport: Vec2::new(1280.0, 800.0),
            touch: false,
            content: Vec2::new(612.0, 792.0),
            pointer: None,
            pointer_down: false,
            pointer_pressed: false,
            pointer_released: false,
            pointer_double: false,
            shift: false,
            secondary_pressed: false,
            secondary_down: false,
            secondary_released: false,
            middle_down: false,
            pointer_delta: Vec2::ZERO,
            velocity: Vec2::ZERO,
            ctrl: false,
            wheel: Vec::new(),
            zoom_delta: 1.0,
            now: Instant::now(),
        }
    }

    fn launch() -> crate::app::LaunchOptions {
        crate::app::LaunchOptions {
            edit: false,
            info: false,
            autoplay: false,
            screenshot: None,
        }
    }

    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join(name)
    }

    /// An app with no window showing `path`.
    fn app_on(path: &Path) -> App {
        let library = crate::state::Library::start(Some(path), None);
        App::new(Some(path.to_path_buf()), library, launch())
    }

    /// Drain the workers until `done`, for at most twenty seconds.
    fn until(app: &mut App, what: &str, done: impl Fn(&App) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !done(app) {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            app.poll_workers();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The document that came in, taken up the way a frame takes it.
    fn take_doc(app: &mut App) {
        let ctx = egui::Context::default();
        app.upload_pending(&ctx);
    }

    /// Esc puts away the selection first, then the find card, and only then
    /// reaches the rest of the ladder: with both up, the window stays open
    /// for two presses.
    #[test]
    fn escape_clears_the_selection_then_closes_find_then_goes_on() {
        let mut app = App::new(None, crate::state::Library::start(None, None), launch());
        app.page_text.select.selection = Some(Selection {
            page: 0,
            start: 0,
            end: 3,
            anchor: 0,
        });
        app.find = Some(Find::new());
        let input = input();
        app.escape(&input);
        assert_eq!(
            app.page_text.select.selection, None,
            "the selection went first"
        );
        assert!(app.find.is_some(), "and the card stayed");
        assert!(!app.quit, "nothing else ran");
        app.escape(&input);
        assert!(app.find.is_none(), "then the card");
        assert!(!app.quit);
        app.escape(&input);
        assert!(app.quit, "and then the ladder carries on as before");
    }

    /// While the find field has the keyboard, nothing reaches the keymap: an
    /// arrow, Space or a letter typed into it turns no page and runs nothing.
    #[test]
    fn the_find_field_swallows_every_key_while_it_has_focus() {
        let mut app = App::new(None, crate::state::Library::start(None, None), launch());
        let mut find = Find::new();
        find.focused = true;
        app.find = Some(find);
        assert_eq!(app.key_taker(), Some(super::super::KeyTaker::Find));
        let ctx = egui::Context::default();
        let press = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let raw = egui::RawInput {
            events: vec![
                press(egui::Key::ArrowRight),
                press(egui::Key::ArrowDown),
                press(egui::Key::Space),
                press(egui::Key::Q),
                press(egui::Key::D),
            ],
            ..Default::default()
        };
        ctx.begin_pass(raw);
        let commands = app.route_keys(&ctx);
        let _ = ctx.end_pass();
        assert!(commands.is_empty(), "keys reached the keymap: {commands:?}");
        // Unfocused, the same keys are commands again.
        if let Some(find) = &mut app.find {
            find.focused = false;
        }
        assert_eq!(app.key_taker(), None);
        ctx.begin_pass(egui::RawInput {
            events: vec![press(egui::Key::ArrowRight)],
            ..Default::default()
        });
        let commands = app.route_keys(&ctx);
        let _ = ctx.end_pass();
        assert!(
            !commands.is_empty(),
            "an arrow with the field unfocused is a command"
        );
    }

    /// The selection's text is what Ctrl+C copies: the selected chars, the
    /// page's line breaks as `\n`, nothing trailing. With nothing selected
    /// there is nothing to copy.
    #[test]
    fn the_copied_string_is_the_selection_with_plain_newlines() {
        let mut app = App::new(None, crate::state::Library::start(None, None), launch());
        let path = PathBuf::from("/x.pdf");
        app.page_text.path = Some(path.clone());
        app.text_arrived(
            &path,
            2,
            Arc::new(layer(&["first line", "second line", ""])),
        );
        assert_eq!(app.selected_text(), None);
        app.page_text.select.selection = Some(Selection {
            page: 2,
            start: 6,
            end: 30,
            anchor: 6,
        });
        assert_eq!(app.selected_text().as_deref(), Some("line\nsecond line"));
        // A layer for another document is not taken.
        app.text_arrived(Path::new("/y.pdf"), 3, Arc::new(layer(&["other"])));
        assert!(app.page_text.layer(3).is_none());
    }

    /// Stepping through a whole document's matches: forward from the page on
    /// screen, across pages, round the end and back, with the count saying
    /// where it is.
    #[test]
    fn find_steps_through_the_matches_of_every_page_and_wraps() {
        if crate::state::no_pdfium() {
            return;
        }
        let path = fixture("n-doc-3p.pdf");
        let mut app = app_on(&path);
        until(&mut app, "the document", |app| app.pending_doc.is_some());
        take_doc(&mut app);
        assert!(app.reading_pdf());
        app.open_find();
        let seq = 7;
        if let Some(find) = &mut app.find {
            find.query = "one".into();
            find.seen = "one".into();
            find.searched = Some("one".into());
            find.seq = seq;
        }
        // The worker's answers, one page at a time: two matches on page 1,
        // one on each of the others.
        let r = |x: f32| {
            vec![Rect::from_corners(
                Point::new(x, 10.0),
                Point::new(x + 20.0, 22.0),
            )]
        };
        for (page, matches) in [
            (0, vec![r(10.0), r(50.0)]),
            (1, vec![r(10.0)]),
            (2, vec![r(10.0)]),
        ] {
            app.found(Found {
                path: path.clone(),
                seq,
                page,
                matches,
                has_text: true,
            });
        }
        // A late answer from a search that was replaced is not counted.
        app.found(Found {
            path: path.clone(),
            seq: seq - 1,
            page: 0,
            matches: vec![r(0.0)],
            has_text: true,
        });
        let find = app.find.as_ref().expect("the card");
        assert_eq!(find.count_label(), "4");
        assert_eq!(find.note(), None);
        let input = input();
        let mut seen = Vec::new();
        for _ in 0..5 {
            app.find_step(1, &input);
            let find = app.find.as_ref().expect("the card");
            seen.push((find.current, find.count_label()));
        }
        assert_eq!(
            seen,
            vec![
                (Some((0, 0)), "1 / 4".to_string()),
                (Some((0, 1)), "2 / 4".to_string()),
                (Some((1, 0)), "3 / 4".to_string()),
                (Some((2, 0)), "4 / 4".to_string()),
                (Some((0, 0)), "1 / 4".to_string()),
            ]
        );
        app.find_step(-1, &input);
        assert_eq!(app.find.as_ref().and_then(|f| f.current), Some((2, 0)));
        // The match to bring into view is the one stepped to.
        assert_eq!(
            app.find.as_ref().and_then(|f| f.reveal).map(|(p, _)| p),
            Some(2)
        );
    }

    /// A protected PDF asks for its password; a wrong one keeps the card up
    /// and says so; the right one opens it. Once open it is viewed and
    /// printed with that password, never edited, and the password is in no
    /// message the app shows or keeps.
    #[test]
    fn a_protected_pdf_opens_with_its_password_and_is_never_edited() {
        if crate::state::no_pdfium() {
            return;
        }
        let path = fixture("zs-locked-2p.pdf");
        let mut app = app_on(&path);
        until(&mut app, "the password card", |app| app.password.is_some());
        assert_eq!(app.error.as_deref(), Some("This PDF needs a password"));
        assert!(app.library.is_locked(&path));

        // Esc: the error view, and Enter there brings the card back.
        app.password = None;
        app.copy_quit();
        assert!(app.password.is_some(), "Enter asked again");

        let guess = "not-the-password-17";
        if let Some(card) = &mut app.password {
            card.text = guess.into();
        }
        app.submit_password();
        until(&mut app, "the wrong answer", |app| {
            app.password.as_ref().is_some_and(|c| c.wrong)
        });
        let card = app.password.as_ref().expect("the card stays up");
        assert!(card.text.is_empty(), "the field is cleared");
        assert!(!card.trying);
        assert_eq!(
            app.library.password(&path),
            None,
            "a wrong password is not kept"
        );
        let shown = [
            app.error.clone(),
            app.library.error(&path).map(str::to_string),
            app.toasts.message().map(str::to_string),
        ];
        for s in shown.iter().flatten() {
            assert!(!s.contains(guess), "the guess is in {s:?}");
        }

        let right = "delight";
        if let Some(card) = &mut app.password {
            card.text = right.into();
        }
        app.submit_password();
        until(&mut app, "the document", |app| app.pending_doc.is_some());
        assert!(app.password.is_none(), "the card has gone");
        assert_eq!(app.error, None);
        take_doc(&mut app);
        assert!(app.reading_pdf());
        assert!(app.is_protected());

        // Printing reopens the file with the password that worked.
        match app.print_source() {
            Some(crate::export::PrintSource::Pdf { password, .. }) => {
                assert_eq!(password.as_deref(), Some(right));
            }
            _ => panic!("a PDF print source"),
        }

        // Edit mode, a form fill and a save as PDF are all refused, out loud.
        app.toasts.clear();
        app.toggle_edit();
        assert!(!app.edit_mode, "edit mode did not open");
        assert_eq!(app.toasts.message(), Some(PROTECTED));
        app.toasts.clear();
        app.answer(0, 0, dlv_doc::edit::FillValue::Toggle(true));
        assert_eq!(app.toasts.message(), Some(PROTECTED));
        assert!(
            app.edit.as_ref().is_none_or(|s| s.doc.is_clean()),
            "no fill was recorded"
        );
        app.toasts.clear();
        app.execute(
            crate::command::Command::Save,
            &input(),
            false,
            crate::keymap::Mods::NONE,
        );
        assert_eq!(app.toasts.message(), Some(PROTECTED));
        assert!(
            app.saver.as_ref().is_none_or(|s| !s.is_busy()),
            "nothing was written"
        );

        // The password is in no string the app shows.
        for s in [
            app.error.clone(),
            app.library.error(&path).map(str::to_string),
            app.toasts.message().map(str::to_string),
            Some(PROTECTED.to_string()),
            Some(dlv_doc::DocError::Password.to_string()),
        ]
        .iter()
        .flatten()
        {
            assert!(!s.contains(right), "the password is in {s:?}");
        }
    }

    /// Every log line written while the capture is installed. The logger is
    /// the process's; other tests' lines land here too, which only makes
    /// the check stricter.
    fn logged() -> &'static Mutex<Vec<String>> {
        static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
        struct Capture;
        impl log::Log for Capture {
            fn enabled(&self, _: &log::Metadata) -> bool {
                true
            }
            fn log(&self, record: &log::Record) {
                LINES
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(record.args().to_string());
            }
            fn flush(&self) {}
        }
        static INSTALLED: std::sync::Once = std::sync::Once::new();
        INSTALLED.call_once(|| {
            if log::set_boxed_logger(Box::new(Capture)).is_ok() {
                log::set_max_level(log::LevelFilter::Trace);
            }
        });
        &LINES
    }

    /// Poll the workers for `ms` milliseconds, to let anything late arrive.
    fn settle(app: &mut App, ms: u64) {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            app.poll_workers();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// `name` from the fixtures, copied into `dir` as `as_name`.
    fn copy_fixture(dir: &Path, name: &str, as_name: &str) -> PathBuf {
        let to = dir.join(as_name);
        std::fs::copy(fixture(name), &to).expect("copy the fixture");
        to
    }

    /// A password with a NUL byte in it is wrong without being tried: it is
    /// not remembered, no open is asked for, and nothing the app shows or
    /// logs carries it.
    #[test]
    fn a_password_with_a_nul_never_reaches_the_worker() {
        if crate::state::no_pdfium() {
            return;
        }
        let lines = logged();
        let path = fixture("zs-locked-2p.pdf");
        let mut app = app_on(&path);
        until(&mut app, "the password card", |app| app.password.is_some());
        let secret = "deli\0ght-nul-secret";
        if let Some(card) = &mut app.password {
            card.text = secret.into();
        }
        app.submit_password();
        let card = app.password.as_ref().expect("the card stays up");
        assert!(card.wrong, "the card says the password is wrong");
        assert!(!card.trying, "nothing is in flight");
        assert!(card.text.is_empty());
        assert!(app.unlocking.is_none());
        assert_eq!(app.library.password(&path), None, "never remembered");
        assert!(app.library.is_locked(&path), "no open was asked for");
        settle(&mut app, 300);
        assert!(app.library.is_locked(&path));
        assert!(app.password.as_ref().is_some_and(|c| c.wrong));
        let shown = [
            app.error.clone(),
            app.library.error(&path).map(str::to_string),
            app.toasts.message().map(str::to_string),
        ];
        let lines = lines.lock().unwrap_or_else(|e| e.into_inner());
        for s in shown.iter().flatten().chain(lines.iter()) {
            assert!(!s.contains("nul-secret"), "the password is in {s:?}");
        }
    }

    /// Every answer ends a try. A failure that is not about the password
    /// closes the card, forgets the password and shows the error; after
    /// Cancel a late answer, wrong or right, changes nothing on screen, and
    /// Enter on the password view always brings the card back.
    #[test]
    fn every_answer_ends_a_password_try() {
        if crate::state::no_pdfium() {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");

        // The file goes away while the card is up.
        let path = copy_fixture(dir.path(), "zs-locked-2p.pdf", "gone.pdf");
        let mut app = app_on(&path);
        until(&mut app, "the password card", |app| app.password.is_some());
        std::fs::remove_file(&path).expect("remove");
        if let Some(card) = &mut app.password {
            card.text = "delight".into();
        }
        app.submit_password();
        until(&mut app, "the try to end", |app| app.unlocking.is_none());
        assert!(app.password.is_none(), "the card closed");
        assert_eq!(
            app.library.password(&path),
            None,
            "the password is forgotten"
        );
        let error = app.error.clone().expect("the error is shown");
        assert_ne!(error, dlv_doc::DocError::Password.to_string());
        assert!(!error.contains("delight"));
        drop(app);

        // Cancel while a wrong try is in flight: no fresh card pops up.
        let path = fixture("zs-locked-2p.pdf");
        let mut app = app_on(&path);
        until(&mut app, "the password card", |app| app.password.is_some());
        if let Some(card) = &mut app.password {
            card.text = "wrong".into();
        }
        app.submit_password();
        app.close_password();
        until(&mut app, "the wrong answer", |app| app.unlocking.is_none());
        settle(&mut app, 100);
        assert!(app.password.is_none(), "the late answer opened nothing");
        assert_eq!(app.error, Some(dlv_doc::DocError::Password.to_string()));
        app.copy_quit();
        assert!(app.password.is_some(), "Enter asks again");

        // Cancel while the right try is in flight: the document it opened
        // is dropped and the file stays locked.
        if let Some(card) = &mut app.password {
            card.text = "delight".into();
        }
        app.submit_password();
        app.close_password();
        until(&mut app, "the right answer", |app| app.unlocking.is_none());
        settle(&mut app, 100);
        assert!(app.pending_doc.is_none(), "nothing came on screen");
        assert!(app.password.is_none());
        assert_eq!(app.error, Some(dlv_doc::DocError::Password.to_string()));
        assert!(app.library.is_locked(&path));
        assert_eq!(app.library.password(&path), None);
        app.copy_quit();
        assert!(app.password.is_some(), "Enter asks again");
        if let Some(card) = &mut app.password {
            card.text = "delight".into();
        }
        app.submit_password();
        until(&mut app, "the document", |app| app.pending_doc.is_some());
        assert!(app.password.is_none());
    }

    /// Whether a document is protected comes from the open that read it: the
    /// same path replaced by a PDF without a password can be edited, and the
    /// password that is no longer needed is forgotten.
    #[test]
    fn protection_comes_from_the_open_not_from_a_remembered_password() {
        if crate::state::no_pdfium() {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let path = copy_fixture(dir.path(), "zs-locked-2p.pdf", "doc.pdf");
        let mut app = app_on(&path);
        until(&mut app, "the password card", |app| app.password.is_some());
        if let Some(card) = &mut app.password {
            card.text = "delight".into();
        }
        app.submit_password();
        until(&mut app, "the document", |app| app.pending_doc.is_some());
        take_doc(&mut app);
        assert!(app.is_protected());

        // The same name, now a PDF anyone can open, read again.
        std::fs::copy(fixture("zc-links-2p.pdf"), &path).expect("replace");
        app.library.forget(&path);
        app.library.request(&path);
        until(&mut app, "the new document", |app| {
            app.pending_doc.is_some()
        });
        take_doc(&mut app);
        assert!(!app.is_protected(), "the new bytes needed no password");
        assert_eq!(app.library.password(&path), None, "and it is forgotten");
        app.toggle_edit();
        assert!(app.edit_mode, "edit mode opens");
    }

    /// The matches of `query` in the PDF at `path`, as the worker counts them.
    fn matches_in(path: &Path, query: &str) -> usize {
        let doc = dlv_doc::vector::open(path, DocKind::Pdf, None).expect("open");
        (0..doc.page_count())
            .map(|p| {
                let layer = doc.text(p);
                layer
                    .find(query)
                    .into_iter()
                    .filter(|r| !layer.runs(r.clone()).is_empty())
                    .count()
            })
            .sum()
    }

    /// A search ends when the worker says so, whatever the page count was
    /// when the card opened: read again with more pages or fewer, the query
    /// runs again on the new document and finishes with its count. Spaces
    /// alone search nothing.
    #[test]
    fn find_runs_again_on_a_changed_document_and_always_ends() {
        if crate::state::no_pdfium() {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let path = copy_fixture(dir.path(), "zc-links-2p.pdf", "doc.pdf");
        let mut app = app_on(&path);
        until(&mut app, "the document", |app| app.pending_doc.is_some());
        take_doc(&mut app);
        app.open_find();
        if let Some(find) = &mut app.find {
            find.query = "e".into();
        }
        let area = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let tick = |app: &mut App| {
            let mut input = input();
            input.now = Instant::now() + FIND_PAUSE * 2;
            app.tick_text(area, &input);
        };
        let search = |app: &mut App, what: &str| {
            let end = Instant::now() + Duration::from_secs(20);
            tick(app);
            while !app.find.as_ref().is_some_and(|f| f.done()) {
                assert!(Instant::now() < end, "timed out waiting for {what}");
                app.poll_workers();
                tick(app);
                std::thread::sleep(Duration::from_millis(5));
            }
            app.find
                .as_ref()
                .map(|f| f.count_label())
                .unwrap_or_default()
        };
        let two = matches_in(&path, "e");
        assert!(two > 0);
        assert_eq!(search(&mut app, "two pages"), two.to_string());

        for (name, what) in [("n-doc-3p.pdf", "more pages"), ("zc-links-2p.pdf", "fewer")] {
            std::fs::copy(fixture(name), &path).expect("replace");
            let want = matches_in(&path, "e");
            app.library.forget(&path);
            app.library.request(&path);
            until(&mut app, "the new document", |app| {
                app.pending_doc.is_some()
            });
            take_doc(&mut app);
            assert!(app.find.is_some(), "the card stays up");
            assert_eq!(search(&mut app, what), want.to_string(), "{what}");
        }

        if let Some(find) = &mut app.find {
            find.query = "   ".into();
        }
        tick(&mut app);
        let mut later = input();
        later.now = Instant::now() + FIND_PAUSE * 4;
        app.tick_text(area, &later);
        let find = app.find.as_ref().expect("the card");
        assert_eq!(find.searched, None, "spaces search nothing");
        assert_eq!(find.count_label(), "");
        assert_eq!(find.note(), None);
    }

    /// A selection drag owns the pointer from press to release: a layer
    /// above taking the pointer, or a field under it, neither ends it nor
    /// gets the release.
    #[test]
    fn a_selection_drag_keeps_the_pointer_until_release() {
        if crate::state::no_pdfium() {
            return;
        }
        let path = fixture("n-doc-3p.pdf");
        let mut app = app_on(&path);
        until(&mut app, "the document", |app| app.pending_doc.is_some());
        take_doc(&mut app);
        let area = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let input = input();
        app.page_text.path = Some(path.clone());
        app.page_text.page = Some(0);
        let text = layer(&["hello world", "next line"]);
        let chars: Vec<Rect> = text.chars().iter().map(|c| c.rect).collect();
        app.text_arrived(&path, 0, Arc::new(text));
        let mapping = app.field_mapping(area, input.now).expect("a mapping");
        let at = |i: usize| mapping.rect_to_screen(chars[i]).center();
        let pointer = |pos, down, pressed, released| crate::edit::Pointer {
            pos: Some(pos),
            down,
            pressed,
            released,
            double: false,
            shift: false,
        };
        assert!(app.text_pointer(area, &input, Some(pointer(at(0), true, true, false)), false));
        assert!(app.page_text.select.pressing());
        // Across the find card (a layer above taking it) and a hot field.
        let mid = at(4);
        assert!(app.text_pointer(area, &input, Some(pointer(mid, true, false, false)), true));
        app.field_hot = Some(0);
        let end = at(15);
        assert!(app.text_pointer(area, &input, Some(pointer(end, true, false, false)), true));
        assert!(
            app.page_text.select.pressing(),
            "the drag is still the selection's"
        );
        assert!(app.text_pointer(area, &input, Some(pointer(end, false, false, true)), true));
        assert!(!app.page_text.select.pressing());
        let sel = app.page_text.select.selection.expect("a selection");
        assert_eq!((sel.start, sel.end), (0, 16));
        // With the press over, a field under the pointer takes it again.
        assert!(!app.text_pointer(area, &input, Some(pointer(at(0), true, true, false)), false));
        // A press whose release was never seen ends on the next frame up.
        app.field_hot = None;
        assert!(app.text_pointer(area, &input, Some(pointer(at(0), true, true, false)), false));
        assert!(!app.text_pointer(
            area,
            &input,
            Some(pointer(at(0), false, false, false)),
            false
        ));
        assert!(!app.page_text.select.pressing());
    }

    #[test]
    fn a_match_off_screen_pans_the_least_distance() {
        let view = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(800.0, 600.0));
        let inside = egui::Rect::from_min_max(egui::pos2(100.0, 100.0), egui::pos2(200.0, 120.0));
        assert_eq!(least_pan(inside, view), egui::Vec2::ZERO);
        let below = inside.translate(egui::vec2(0.0, 700.0));
        assert_eq!(least_pan(below, view), egui::vec2(0.0, -220.0));
        let left = inside.translate(egui::vec2(-300.0, 0.0));
        assert_eq!(least_pan(left, view), egui::vec2(200.0, 0.0));
    }
}
