//! The Print dialog (`Ctrl`+`p`): which printer, how many, which pages, what
//! paper — one setting per row, and a Print button at the bottom.
//!
//! **Save-as's grammar, kept and shrunk** (`ui::saveas` says why each rule is
//! there). `↑`/`↓` walk the rows and wrap, `←`/`→` move within the focused
//! one, Enter prints from anywhere on the card, Esc closes it, and every row
//! is a mouse target as well as a keyboard one — the ✕ in the corner too,
//! which is Esc as a thing to click. The keys are not written on the card:
//! the button and the ✕ say what there is to do. Rows that would do nothing are
//! not drawn: no Pages row for a picture or a one-page PDF, no Scale row for
//! anything that is not a PDF (a picture always fits the page), no Colour row
//! on a printer that only has grey, no Duplex row on one that cannot turn the
//! paper over.
//!
//! **One line per row**, the label beside its control rather than above it.
//! Save-as can spend a line on a label; a PDF on a duplex printer has nine
//! rows here, and they have to fit the viewer's 600-point window with room to
//! spare.
//!
//! **What it knows about printers it learns on a thread.** `lpstat` and
//! `lpoptions` are a scheduler round trip each — milliseconds, usually, and
//! seconds when cupsd is waking a USB printer — so the card opens at once,
//! says it is looking, and fills in when the answers ring the doorbell every
//! worker rings. A printer's options are asked for once and kept, so cycling
//! back to one is instant.
//!
//! The one real widget is the page-range field, an egui `TextEdit` for the
//! rename field's reason: a caret, a selection and an IME are not worth
//! hand-rolling. While it has the keyboard the arrows are the caret's, and Esc
//! steps back out to the row rather than closing the card — the field is
//! where a typo happens, and losing the whole dialog to one is the wrong size
//! of undo.

use std::sync::mpsc::{self, Receiver, Sender};

use egui::{Align2, Color32, CornerRadius, FontId, Painter, Rect, Stroke, StrokeKind, Vec2};

use crate::cups::{self, LpRequest, Orientation, Printer, PrinterOption};
use crate::state::Waker;
use crate::ui::editbar::Hit;

use super::hover::{pressed_rect, Hovers};
use super::{mix, text_width, ACCENT, CARD_PADDING, DANGER, FONT_SIZE, TEXT, TEXT_DIM};

const WIDTH: f32 = 420.0;
/// Save-as's inset, so the two cards read as one family.
const PAD: f32 = CARD_PADDING + 4.0;
const TITLE_SIZE: f32 = 16.0;
const TITLE_LINE: f32 = 20.0;
const HEADER_GAP: f32 = 14.0;
/// The label column. Wide enough for "Orientation" with air after it.
const LABEL_W: f32 = 96.0;
const ROW_H: f32 = 28.0;
const ROW_GAP: f32 = 8.0;
/// The footnote's band, between the last row and the button: the line, and
/// clear air under it — a hint resting on the button reads as part of it.
const NOTE_H: f32 = 28.0;
/// The message, on a card with no rows yet.
const MESSAGE_H: f32 = 24.0;
const BTN_H: f32 = 34.0;
/// The button's corner, and — with [`PAD`] added — the card's own: the button
/// sits in the card's bottom corners with the same margin on every side, so
/// the two corners are concentric.
const BTN_ROUNDING: u8 = 7;
const PANEL_ROUNDING: u8 = BTN_ROUNDING + PAD as u8;
const SEG_ROUNDING: u8 = 9;
/// A cycler's two arrows.
const ARROW_W: f32 = 30.0;
/// The ✕'s box, its grab margin and its hover wash — Save-as's
/// (`ui::saveas`'s `CLOSE`, `CLOSE_GRAB` and `CLOSE_WASH` say why each is the
/// size it is).
const CLOSE: f32 = TITLE_LINE;
const CLOSE_GRAB: f32 = 6.0;
const CLOSE_WASH: f32 = 3.5;
/// The page-range field, and the gap between it and the Pages segments.
const FIELD_W: f32 = 100.0;
const FIELD_GAP: f32 = 8.0;

/// Save-as's palette, for the same controls.
const FOCUS: Color32 = Color32::from_rgb(95, 121, 180);
const PLATE: Color32 = Color32::from_rgb(31, 35, 53);
const EDGE: Color32 = Color32::from_rgb(59, 66, 97);
const INERT: Color32 = Color32::from_rgb(84, 92, 126);
const BAD_EDGE: Color32 = Color32::from_rgb(170, 100, 118);

/// One row of the card — a stop on the vertical walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Printer,
    Copies,
    Pages,
    Paper,
    Orientation,
    Scale,
    Colour,
    Duplex,
    Quality,
    Print,
}

impl Stop {
    fn label(self) -> &'static str {
        match self {
            Stop::Printer => "Printer",
            Stop::Copies => "Copies",
            Stop::Pages => "Pages",
            Stop::Paper => "Paper",
            Stop::Orientation => "Orientation",
            Stop::Scale => "Scale",
            Stop::Colour => "Colour",
            Stop::Duplex => "Duplex",
            Stop::Quality => "Quality",
            Stop::Print => "Print",
        }
    }

    /// A cycler steps through a list too long to lay out — every printer,
    /// every paper size, ninety-nine copies. Everything else is segments.
    fn cycles(self) -> bool {
        matches!(self, Stop::Printer | Stop::Copies | Stop::Paper)
    }
}

/// Which pages of a PDF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pages {
    All,
    This,
    Range,
}

const PAGES: [Pages; 3] = [Pages::All, Pages::This, Pages::Range];
const ORIENTATIONS: [Orientation; 3] = [
    Orientation::Auto,
    Orientation::Portrait,
    Orientation::Landscape,
];
/// The PPD's duplex values, in the order the segments show them, and what a
/// person calls each one.
const DUPLEX: [(&str, &str); 3] = [
    ("None", "Off"),
    ("DuplexNoTumble", "Long edge"),
    ("DuplexTumble", "Short edge"),
];

/// What the pointer is over. Finer than [`Stop`]: a click has to know which
/// arrow or which segment it landed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// One of a cycler's arrows, and which way it steps.
    Step(Stop, i32),
    /// One segment of a row.
    Seg(Stop, usize),
    /// The page-range field.
    Range,
    Print,
    /// The ✕ in the title's corner: Esc.
    Close,
}

impl Target {
    /// The row a press on this lands on. The ✕ is on none of them.
    pub fn stop(self) -> Option<Stop> {
        match self {
            Target::Step(stop, _) | Target::Seg(stop, _) => Some(stop),
            Target::Range => Some(Stop::Pages),
            Target::Print => Some(Stop::Print),
            Target::Close => None,
        }
    }
}

/// The hover key for whatever `target` is, in the shared tracker's
/// `ExportRow` space — numbered clear of Save-as's and the signature card's,
/// though only one of the three is ever up.
pub fn hover_id(target: Target) -> usize {
    const BASE: usize = 300;
    match target {
        Target::Step(stop, d) => BASE + stop as usize * 8 + usize::from(d > 0),
        Target::Seg(stop, i) => BASE + stop as usize * 8 + i.min(7),
        Target::Range => BASE + 96,
        Target::Print => BASE + 97,
        Target::Close => BASE + 98,
    }
}

/// What the discovery thread answers with.
enum Answer {
    Printers(Result<Vec<Printer>, String>),
    Options(String, Result<Vec<PrinterOption>, String>),
}

/// The card's state. Absent when it is not up.
pub struct PrintDialog {
    /// The source file's name — the title, and the CUPS job's.
    pub name: String,
    /// A PDF's page count and the page on screen, zero-based. `None` for
    /// everything that prints as one picture.
    pdf: Option<(usize, usize)>,
    /// `None` until `lpstat` has answered.
    printers: Option<Result<Vec<Printer>, String>>,
    printer: usize,
    /// Each printer's options once `lpoptions` has answered for it. A printer
    /// whose options could not be read has an empty list here — it can still
    /// print, on its own defaults.
    options: Vec<(String, Vec<PrinterOption>)>,
    /// Printers whose options have been asked for, so a quick `→ ← →` does
    /// not start three threads asking the same question.
    asked: Vec<String>,
    /// Printers whose options could not be read, and `lpoptions`' reason —
    /// so the footnote can say the card is printing on that printer's
    /// defaults rather than letting an empty list pass for a printer with no
    /// choices.
    option_errors: Vec<(String, String)>,
    pub focus: Stop,
    pub copies: u32,
    pub pages: Pages,
    pub range: String,
    /// The range field has the keyboard.
    pub typing: bool,
    paper: usize,
    pub orientation: Orientation,
    /// Fit the page to the paper (a PDF's Scale row; off, actual size, to
    /// start with). Pictures always fit.
    pub fit: bool,
    colour: bool,
    duplex: usize,
    quality: usize,
    tx: Sender<Answer>,
    rx: Receiver<Answer>,
    waker: Waker,
}

impl PrintDialog {
    /// Put the card up and start asking CUPS what there is: the printers,
    /// then the options of the one the card will open on. Both answers come
    /// back on the channel, and `waker` is rung after each.
    pub fn open(name: String, pdf: Option<(usize, usize)>, waker: Waker) -> PrintDialog {
        let (tx, rx) = mpsc::channel();
        let (thread_tx, thread_waker) = (tx.clone(), waker.clone());
        std::thread::spawn(move || {
            let printers = cups::list_printers();
            let first = printers
                .as_ref()
                .ok()
                .and_then(|list| starting_printer(list))
                .map(|p| p.name.clone());
            if thread_tx.send(Answer::Printers(printers)).is_err() {
                return;
            }
            thread_waker();
            if let Some(name) = first {
                let options = cups::printer_options(&name);
                if thread_tx.send(Answer::Options(name, options)).is_ok() {
                    thread_waker();
                }
            }
        });
        PrintDialog {
            name,
            pdf,
            printers: None,
            printer: 0,
            options: Vec::new(),
            asked: Vec::new(),
            option_errors: Vec::new(),
            focus: Stop::Printer,
            copies: 1,
            pages: Pages::All,
            range: String::new(),
            typing: false,
            paper: 0,
            orientation: Orientation::Auto,
            // Actual size: a PDF is almost always laid out for the paper
            // already, and fitting it shrinks every page a little for the
            // printer's margins.
            fit: false,
            colour: true,
            duplex: 0,
            quality: 0,
            tx,
            rx,
            waker,
        }
    }

    /// Take in whatever the thread has answered. `true` when something
    /// changed, which is what tells the event loop it has a frame to draw.
    pub fn poll(&mut self) -> bool {
        let mut got = false;
        while let Ok(answer) = self.rx.try_recv() {
            got = true;
            match answer {
                Answer::Printers(list) => {
                    match &list {
                        Ok(printers) => {
                            let start = starting_printer(printers);
                            self.printer = start
                                .and_then(|p| printers.iter().position(|q| q.name == p.name))
                                .unwrap_or(0);
                            // The thread that found it is already asking.
                            if let Some(p) = start {
                                self.asked.push(p.name.clone());
                            }
                        }
                        Err(e) => log::warn!("print: {e}"),
                    }
                    self.printers = Some(list);
                }
                Answer::Options(name, options) => {
                    self.option_errors.retain(|(n, _)| *n != name);
                    let options = match options {
                        Ok(options) => options,
                        Err(e) => {
                            log::warn!("print: {name}'s options: {e}");
                            self.option_errors.push((name.clone(), e));
                            Vec::new()
                        }
                    };
                    self.options.retain(|(n, _)| *n != name);
                    self.options.push((name.clone(), options));
                    if self.printer_name() == Some(name.as_str()) {
                        self.apply_defaults();
                    }
                }
            }
        }
        if got {
            self.settle_focus();
        }
        got
    }

    /// The printers, once there are any.
    fn printer_list(&self) -> &[Printer] {
        match &self.printers {
            Some(Ok(list)) => list,
            _ => &[],
        }
    }

    fn current_printer(&self) -> Option<&Printer> {
        self.printer_list().get(self.printer)
    }

    pub fn printer_name(&self) -> Option<&str> {
        self.current_printer().map(|p| p.name.as_str())
    }

    /// The current printer's options, or `None` while they are being asked
    /// for.
    fn current_options(&self) -> Option<&[PrinterOption]> {
        let name = self.printer_name()?;
        self.options
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, o)| o.as_slice())
    }

    fn option(&self, keyword: &str) -> Option<&PrinterOption> {
        self.current_options()?
            .iter()
            .find(|o| o.keyword == keyword)
    }

    fn values(&self, keyword: &str) -> &[String] {
        self.option(keyword)
            .map(|o| o.values.as_slice())
            .unwrap_or(&[])
    }

    fn paper_values(&self) -> &[String] {
        self.values("PageSize")
    }

    fn quality_values(&self) -> &[String] {
        self.values("cupsPrintQuality")
    }

    /// The `ColorModel` values for grey and for colour — `None` unless the
    /// printer has both, because one of them alone is not a choice.
    ///
    /// Grey is `Gray` where the driver has it, else whichever value says grey
    /// in its name. Colour is the driver's default when that is not grey, else
    /// the first value that is not.
    fn colour_values(&self) -> Option<(String, String)> {
        let o = self.option("ColorModel")?;
        let grey = o
            .values
            .iter()
            .find(|v| *v == "Gray")
            .or_else(|| o.values.iter().find(|v| is_grey(v)))?;
        let colour = o
            .default_value()
            .filter(|v| !is_grey(v))
            .or_else(|| o.values.iter().find(|v| !is_grey(v)).map(String::as_str))?;
        Some((grey.clone(), colour.to_string()))
    }

    /// The duplex segments this printer can actually do, as `(value, label)`.
    fn duplex_choices(&self) -> Vec<(&'static str, &'static str)> {
        let Some(o) = self.option("Duplex") else {
            return Vec::new();
        };
        DUPLEX
            .iter()
            .copied()
            .filter(|(v, _)| o.values.iter().any(|x| x == v))
            .collect()
    }

    /// Paper, colour, duplex and quality back to what *this* printer's driver
    /// starred. Run when its options land and when the printer row moves to
    /// it: a paper size picked for one printer is an index into another
    /// printer's list.
    fn apply_defaults(&mut self) {
        self.paper = self.option("PageSize").map(|o| o.default).unwrap_or(0);
        self.quality = self
            .option("cupsPrintQuality")
            .map(|o| o.default)
            .unwrap_or(0);
        self.colour = self
            .option("ColorModel")
            .and_then(PrinterOption::default_value)
            .is_none_or(|v| !is_grey(v));
        let starred = self
            .option("Duplex")
            .and_then(PrinterOption::default_value)
            .map(str::to_string);
        self.duplex = self
            .duplex_choices()
            .iter()
            .position(|(v, _)| Some(*v) == starred.as_deref())
            .unwrap_or(0);
    }

    /// The rows the card has right now, Print last. Empty until there is a
    /// printer to print on.
    pub fn stops(&self) -> Vec<Stop> {
        if self.printer_list().is_empty() {
            return Vec::new();
        }
        let mut out = vec![Stop::Printer, Stop::Copies];
        if self.pdf.is_some_and(|(n, _)| n > 1) {
            out.push(Stop::Pages);
        }
        if self.paper_values().len() > 1 {
            out.push(Stop::Paper);
        }
        out.push(Stop::Orientation);
        if self.pdf.is_some() {
            out.push(Stop::Scale);
        }
        if self.colour_values().is_some() {
            out.push(Stop::Colour);
        }
        if self.duplex_choices().len() > 1 {
            out.push(Stop::Duplex);
        }
        if self.quality_values().len() > 1 {
            out.push(Stop::Quality);
        }
        out.push(Stop::Print);
        out
    }

    /// `↑`/`↓` — one row, wrapping at both ends. Leaving the Pages row
    /// leaves its field too.
    pub fn step_focus(&mut self, delta: i32) {
        let stops = self.stops();
        if stops.is_empty() {
            return;
        }
        let here = stops.iter().position(|s| *s == self.focus).unwrap_or(0);
        self.focus = stops[(here as i32 + delta).rem_euclid(stops.len() as i32) as usize];
        self.typing = false;
    }

    /// Keep the focus on a row that still exists — the printer-specific rows
    /// come and go with the printer, and a focus left on a row that is not
    /// drawn is a focus nothing can move off.
    fn settle_focus(&mut self) {
        let stops = self.stops();
        if !stops.is_empty() && !stops.contains(&self.focus) {
            self.focus = stops[0];
        }
    }

    /// `←`/`→` — move within the focused row. Lists wrap, like Save-as's
    /// format picker; the copy count stops at its ends.
    ///
    /// On the Pages row `→` from Range goes *into* the field, which is where
    /// the field is, and arriving on Range from either side does the same:
    /// choosing a range and typing it are one act.
    pub fn step_value(&mut self, delta: i32) {
        let wrap = |i: usize, n: usize| (i as i32 + delta).rem_euclid(n.max(1) as i32) as usize;
        match self.focus {
            Stop::Printer => self.step_printer(delta),
            Stop::Copies => self.copies = (self.copies as i32 + delta).clamp(1, 99) as u32,
            Stop::Pages => {
                if self.pages == Pages::Range && delta > 0 {
                    self.typing = true;
                    return;
                }
                let at = PAGES.iter().position(|p| *p == self.pages).unwrap_or(0);
                self.set_pages(PAGES[wrap(at, PAGES.len())]);
            }
            Stop::Paper => self.paper = wrap(self.paper, self.paper_values().len()),
            Stop::Orientation => {
                let at = ORIENTATIONS
                    .iter()
                    .position(|o| *o == self.orientation)
                    .unwrap_or(0);
                self.orientation = ORIENTATIONS[wrap(at, ORIENTATIONS.len())];
            }
            Stop::Scale => self.fit = !self.fit,
            Stop::Colour => self.colour = !self.colour,
            Stop::Duplex => self.duplex = wrap(self.duplex, self.duplex_choices().len()),
            Stop::Quality => self.quality = wrap(self.quality, self.quality_values().len()),
            Stop::Print => {}
        }
    }

    fn set_pages(&mut self, pages: Pages) {
        self.pages = pages;
        self.typing = pages == Pages::Range;
    }

    /// A page range typed in from outside — the `DLV_DEBUG_CMDS` `print=1-2`
    /// step (§8), which is the one thing on the card a script has no command
    /// for.
    pub fn set_range(&mut self, range: String) {
        self.pages = Pages::Range;
        self.range = range;
        self.focus = Stop::Pages;
    }

    fn step_printer(&mut self, delta: i32) {
        let n = self.printer_list().len();
        if n < 2 {
            return;
        }
        self.printer = (self.printer as i32 + delta).rem_euclid(n as i32) as usize;
        let Some(name) = self.printer_name().map(str::to_string) else {
            return;
        };
        if self.options.iter().any(|(n, _)| *n == name) {
            self.apply_defaults();
        } else if !self.asked.contains(&name) {
            self.asked.push(name.clone());
            let (tx, waker) = (self.tx.clone(), self.waker.clone());
            std::thread::spawn(move || {
                let options = cups::printer_options(&name);
                if tx.send(Answer::Options(name, options)).is_ok() {
                    waker();
                }
            });
        }
        self.settle_focus();
    }

    /// Can this arrow move anything? A dead arrow neither lights nor answers.
    fn can_step(&self, stop: Stop, delta: i32) -> bool {
        match stop {
            Stop::Printer => self.printer_list().len() > 1,
            Stop::Copies => match delta < 0 {
                true => self.copies > 1,
                false => self.copies < 99,
            },
            Stop::Paper => self.paper_values().len() > 1,
            _ => false,
        }
    }

    /// A press on the card: focus its row, then do what the target says. A
    /// row of alternatives is one decision, so a segment acts on the press —
    /// Save-as's rule — and the button waits for the release (the app's).
    pub fn press(&mut self, target: Target) {
        if let Some(stop) = target.stop() {
            self.focus = stop;
        }
        self.typing = false;
        match target {
            Target::Step(stop, delta) => {
                if self.can_step(stop, delta) {
                    self.step_value(delta);
                }
            }
            Target::Seg(Stop::Pages, i) => self.set_pages(PAGES[i.min(PAGES.len() - 1)]),
            Target::Seg(Stop::Orientation, i) => {
                self.orientation = ORIENTATIONS[i.min(ORIENTATIONS.len() - 1)]
            }
            Target::Seg(Stop::Scale, i) => self.fit = i == 0,
            Target::Seg(Stop::Colour, i) => self.colour = i == 0,
            Target::Seg(Stop::Duplex, i) => self.duplex = i,
            Target::Seg(Stop::Quality, i) => self.quality = i,
            Target::Seg(..) | Target::Print | Target::Close => {}
            Target::Range => self.typing = true,
        }
    }

    /// The segments a row shows.
    fn segments(&self, stop: Stop) -> Vec<String> {
        let owned = |list: &[&str]| list.iter().map(|s| s.to_string()).collect();
        match stop {
            Stop::Pages => owned(&["All", "This page", "Range"]),
            Stop::Orientation => owned(&["Auto", "Portrait", "Landscape"]),
            Stop::Scale => owned(&["Fit page", "Actual size"]),
            Stop::Colour => owned(&["Colour", "Greyscale"]),
            Stop::Duplex => self
                .duplex_choices()
                .iter()
                .map(|(_, label)| label.to_string())
                .collect(),
            Stop::Quality => self.quality_values().to_vec(),
            _ => Vec::new(),
        }
    }

    fn selected(&self, stop: Stop) -> usize {
        match stop {
            Stop::Pages => PAGES.iter().position(|p| *p == self.pages).unwrap_or(0),
            Stop::Orientation => ORIENTATIONS
                .iter()
                .position(|o| *o == self.orientation)
                .unwrap_or(0),
            Stop::Scale => usize::from(!self.fit),
            Stop::Colour => usize::from(!self.colour),
            Stop::Duplex => self.duplex,
            Stop::Quality => self.quality,
            _ => 0,
        }
    }

    /// What a cycler shows: the value, and a dim note after it.
    fn cycler_text(&self, stop: Stop) -> (String, Option<String>) {
        match stop {
            Stop::Printer => match self.current_printer() {
                Some(p) => (p.name.clone(), (p.state != "idle").then(|| p.state.clone())),
                None => (String::new(), None),
            },
            Stop::Copies => (self.copies.to_string(), None),
            Stop::Paper => (
                self.paper_values()
                    .get(self.paper)
                    .cloned()
                    .unwrap_or_default(),
                None,
            ),
            _ => (String::new(), None),
        }
    }

    /// What is wrong with the card as it stands, as the footnote says it.
    pub fn error(&self) -> Option<String> {
        let (count, _) = self.pdf?;
        match self.pages {
            Pages::Range if count > 1 => cups::validate_pages(&self.range, count).err(),
            _ => None,
        }
    }

    /// Can Enter print? Not before there is a printer, not while its options
    /// are on their way — they decide the paper — and not with a page range
    /// `lp` would refuse.
    pub fn ready(&self) -> bool {
        self.current_options().is_some() && self.error().is_none()
    }

    /// The line between the rows and the button, and its colour: what is
    /// wrong with the card, else what it is still waiting for — and nothing
    /// once it is ready. A printer whose settings could not be read is said
    /// here rather than left to look like one with nothing to choose.
    fn footnote(&self) -> Option<(String, Color32)> {
        if let Some(e) = self.error() {
            return Some((e, DANGER));
        }
        let printer = self.printer_name().unwrap_or("the printer");
        let unread = self.option_errors.iter().any(|(n, _)| n == printer);
        match self.current_options() {
            None => Some((format!("Reading {printer}’s settings…"), TEXT_DIM)),
            Some(_) if unread => Some((
                format!("Couldn't read {printer}'s settings — printing on its defaults"),
                TEXT_DIM,
            )),
            Some(_) => None,
        }
    }

    /// Whether a PDF's pages should be drawn in grey: greyscale was chosen,
    /// or the printer's colour modes are all grey ones. A printer whose
    /// options could not be read is drawn for in colour, which every printer
    /// can print.
    fn grey(&self) -> bool {
        if self.colour_values().is_some() {
            return !self.colour;
        }
        self.option("ColorModel")
            .is_some_and(|o| !o.values.is_empty() && o.values.iter().all(|v| is_grey(v)))
    }

    /// The `lp` call the card describes, once it is [`ready`](Self::ready).
    pub fn request(&self) -> Option<LpRequest> {
        if !self.ready() {
            return None;
        }
        let printer = self.printer_name()?.to_string();
        let pages = match self.pdf {
            Some((count, page)) if count > 1 => match self.pages {
                Pages::All => None,
                Pages::This => Some((page + 1).to_string()),
                Pages::Range => Some(cups::pages_arg(&self.range)),
            },
            _ => None,
        };
        let duplex = self.duplex_choices();
        let quality = self.quality_values();
        Some(LpRequest {
            printer,
            copies: self.copies,
            pages,
            // Sent even when the row is not drawn: one size is still a size,
            // and saying it costs nothing.
            page_size: self.paper_values().get(self.paper).cloned(),
            orientation: self.orientation,
            fit_to_page: self.pdf.is_none() || self.fit,
            color_model: self
                .colour_values()
                .map(|(grey, colour)| if self.colour { colour } else { grey }),
            grey: self.grey(),
            duplex: (duplex.len() > 1)
                .then(|| duplex.get(self.duplex).map(|(v, _)| v.to_string()))
                .flatten(),
            quality: (quality.len() > 1)
                .then(|| quality.get(self.quality).cloned())
                .flatten(),
            title: self.name.clone(),
        })
    }
}

/// The printer the card opens on: CUPS's default, else the first one.
fn starting_printer(list: &[Printer]) -> Option<&Printer> {
    list.iter().find(|p| p.is_default).or(list.first())
}

fn is_grey(value: &str) -> bool {
    let v = value.to_ascii_lowercase();
    v.contains("gray") || v.contains("grey")
}

// ── Layout ─────────────────────────────────────────────────────────────────

/// Every rectangle the card draws into, computed once so drawing and hit
/// testing cannot disagree about where anything is.
pub struct Layout {
    pub panel: Rect,
    pub header_y: f32,
    /// Each row and its control — the label is drawn in the column to its
    /// left.
    pub rows: Vec<(Stop, Rect)>,
    /// The page-range field, while Range is chosen.
    pub field: Option<Rect>,
    /// Where the footnote goes — or, on a card with no rows, the message.
    pub note: egui::Pos2,
    pub button: Option<Rect>,
    /// The ✕, in the title line's right end.
    pub close: Rect,
}

pub fn layout(area: Rect, d: &PrintDialog) -> Layout {
    let stops = d.stops();
    let rows: Vec<Stop> = stops
        .iter()
        .copied()
        .filter(|s| *s != Stop::Print)
        .collect();
    let body = match stops.is_empty() {
        true => MESSAGE_H,
        false => rows.len() as f32 * (ROW_H + ROW_GAP) + NOTE_H + BTN_H,
    };
    let height = PAD * 2.0 + TITLE_LINE + HEADER_GAP + body;
    let panel = Rect::from_center_size(area.center(), Vec2::new(WIDTH, height));
    let x = panel.left() + PAD;
    let control_x = x + LABEL_W;
    let control_w = panel.right() - PAD - control_x;
    let header_y = panel.top() + PAD + TITLE_LINE / 2.0;

    let mut y = panel.top() + PAD + TITLE_LINE + HEADER_GAP;
    let mut out = Vec::with_capacity(rows.len());
    let mut field = None;
    for stop in rows {
        let mut w = control_w;
        if stop == Stop::Pages {
            // The field's slot is held whether or not it is showing, so
            // choosing Range does not slide the segments out from under the
            // pointer that chose it.
            w = control_w - FIELD_W - FIELD_GAP;
            if d.pages == Pages::Range {
                field = Some(Rect::from_min_size(
                    egui::pos2(control_x + w + FIELD_GAP, y),
                    Vec2::new(FIELD_W, ROW_H),
                ));
            }
        }
        out.push((
            stop,
            Rect::from_min_size(egui::pos2(control_x, y), Vec2::new(w, ROW_H)),
        ));
        y += ROW_H + ROW_GAP;
    }
    let button = (!stops.is_empty()).then(|| {
        Rect::from_min_size(
            egui::pos2(x, panel.bottom() - PAD - BTN_H),
            Vec2::new(WIDTH - PAD * 2.0, BTN_H),
        )
    });
    let close = Rect::from_min_size(
        egui::pos2(panel.right() - PAD - CLOSE, panel.top() + PAD),
        Vec2::splat(CLOSE),
    );
    Layout {
        panel,
        header_y,
        rows: out,
        field,
        note: egui::pos2(x, y + 3.0),
        button,
        close,
    }
}

/// The cells of a segmented row.
fn cells(strip: Rect, n: usize) -> Vec<Rect> {
    let w = strip.width() / n.max(1) as f32;
    (0..n)
        .map(|i| {
            Rect::from_min_size(
                egui::pos2(strip.left() + i as f32 * w, strip.top()),
                Vec2::new(w, strip.height()),
            )
        })
        .collect()
}

/// A cycler's two arrows, left and right.
fn arrows(ctrl: Rect) -> (Rect, Rect) {
    (
        Rect::from_min_size(ctrl.left_top(), Vec2::new(ARROW_W, ctrl.height())),
        Rect::from_min_size(
            egui::pos2(ctrl.right() - ARROW_W, ctrl.top()),
            Vec2::new(ARROW_W, ctrl.height()),
        ),
    )
}

/// What `pos` is over, if anything.
pub fn hit(area: Rect, d: &PrintDialog, pos: egui::Pos2) -> Option<Target> {
    let l = layout(area, d);
    if l.close.expand(CLOSE_GRAB).contains(pos) {
        return Some(Target::Close);
    }
    if l.button.is_some_and(|b| b.contains(pos)) {
        // A greyed button is no target: no pointing hand and no hover for a
        // click that would do nothing, as Enter would do nothing.
        return d.ready().then_some(Target::Print);
    }
    if l.field.is_some_and(|f| f.contains(pos)) {
        return Some(Target::Range);
    }
    let (stop, ctrl) = l.rows.iter().find(|(_, r)| r.contains(pos))?;
    if stop.cycles() {
        // The halves, not just the glyphs: the whole plate is the control,
        // and a click a few points wide of an arrow meant that arrow.
        let delta = if pos.x < ctrl.center().x { -1 } else { 1 };
        return d
            .can_step(*stop, delta)
            .then_some(Target::Step(*stop, delta));
    }
    let n = d.segments(*stop).len();
    let i = cells(*ctrl, n)
        .iter()
        .position(|c| c.contains(pos))
        .unwrap_or(n.saturating_sub(1));
    Some(Target::Seg(*stop, i))
}

pub fn covers(area: Rect, d: &PrintDialog, pos: egui::Pos2) -> bool {
    layout(area, d).panel.contains(pos)
}

// ── Drawing ────────────────────────────────────────────────────────────────

/// Draw the card, and put the range field's real widget into the hole the
/// painter leaves for it.
pub fn draw(
    ui: &mut egui::Ui,
    painter: &Painter,
    area: Rect,
    d: &mut PrintDialog,
    hovers: &Hovers,
) -> Layout {
    // A scrim: this is a modal, and the picture behind it is not what the eye
    // should be on.
    painter.rect_filled(area, 0, Color32::from_rgba_unmultiplied(0, 0, 0, 120));
    let l = layout(area, d);
    // Opaque under the usual card, like Save-as: a question about the picture
    // should not have the picture showing through it.
    painter.rect_filled(
        l.panel,
        CornerRadius::same(PANEL_ROUNDING),
        Color32::from_rgb(22, 22, 30),
    );
    painter.rect_filled(l.panel, CornerRadius::same(PANEL_ROUNDING), super::CARD_BG);

    // "Print", and what is being printed after it, dimmed — the file is
    // context, the verb is the card.
    let title_x = l.panel.left() + PAD;
    painter.text(
        egui::pos2(title_x, l.header_y),
        Align2::LEFT_CENTER,
        "Print",
        FontId::proportional(TITLE_SIZE),
        TEXT,
    );
    let name_x = title_x + text_width(painter, "Print", TITLE_SIZE) + 8.0;
    let room = l.close.left() - 8.0 - name_x;
    painter.text(
        egui::pos2(name_x, l.header_y + 1.0),
        Align2::LEFT_CENTER,
        elide(painter, &d.name, 13.0, room),
        FontId::proportional(13.0),
        TEXT_DIM,
    );

    if l.button.is_none() {
        draw_message(painter, &l, d);
    } else {
        for (stop, ctrl) in &l.rows {
            let focused = d.focus == *stop;
            painter.text(
                egui::pos2(title_x, ctrl.center().y),
                Align2::LEFT_CENTER,
                stop.label(),
                FontId::proportional(FONT_SIZE),
                if focused { ACCENT } else { TEXT_DIM },
            );
            if stop.cycles() {
                draw_cycler(painter, *ctrl, d, *stop, focused, hovers);
            } else {
                // While the field has the keyboard the outline goes to the
                // field: one focus ring on a row, on the thing that is
                // listening.
                draw_seg(
                    painter,
                    *ctrl,
                    &d.segments(*stop),
                    d.selected(*stop),
                    focused && !d.typing,
                    *stop,
                    hovers,
                );
            }
        }
        draw_field(ui, painter, &l, d, hovers);
        if let Some((note, colour)) = d.footnote() {
            painter.text(
                l.note,
                Align2::LEFT_TOP,
                elide(painter, &note, 11.0, WIDTH - PAD * 2.0),
                FontId::proportional(11.0),
                colour,
            );
        }
        if let Some(button) = l.button {
            draw_button(painter, button, d, hovers);
        }
    }
    draw_close(painter, l.close, hovers);

    painter.rect_stroke(
        l.panel,
        CornerRadius::same(PANEL_ROUNDING),
        Stroke::new(1.0, super::CARD_EDGE),
        StrokeKind::Inside,
    );
    l
}

/// The card before there are rows: still looking, or nothing to look at.
fn draw_message(painter: &Painter, l: &Layout, d: &PrintDialog) {
    let (message, colour) = match &d.printers {
        None => ("Looking for printers…".to_string(), TEXT_DIM),
        Some(Ok(_)) => ("No printers are set up".to_string(), DANGER),
        Some(Err(e)) => (e.clone(), DANGER),
    };
    painter.text(
        l.note,
        Align2::LEFT_TOP,
        elide(painter, &message, FONT_SIZE + 1.0, WIDTH - PAD * 2.0),
        FontId::proportional(FONT_SIZE + 1.0),
        colour,
    );
}

/// The ✕: the signature card's, drawn rather than typed so it sits on its
/// box's centre whatever the font's `×` looks like.
fn draw_close(painter: &Painter, r: Rect, hovers: &Hovers) {
    let key = Hit::ExportRow(hover_id(Target::Close));
    let (hover, press) = (hovers.hover(key), hovers.press(key));
    let r = pressed_rect(r, press);
    if hover > 0.0 {
        // Wider than the glyph's own box, so the `×` sits in the wash rather
        // than wearing it — still inside `CLOSE_GRAB`, so nothing about the
        // target moves.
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

/// The range field: a plate in the pickers' own shape, and egui's `TextEdit`
/// on it. It holds egui's focus exactly while [`PrintDialog::typing`] says
/// so, which is what keeps a `→` on the Pages row from typing nothing into a
/// field that is not listening.
fn draw_field(
    ui: &mut egui::Ui,
    painter: &Painter,
    l: &Layout,
    d: &mut PrintDialog,
    hovers: &Hovers,
) {
    let Some(field) = l.field else { return };
    let hover = hovers.hover(Hit::ExportRow(hover_id(Target::Range)));
    let bad = d.error().is_some() && !d.range.trim().is_empty();
    painter.rect_filled(field, CornerRadius::same(SEG_ROUNDING), PLATE);
    painter.rect_stroke(
        field,
        CornerRadius::same(SEG_ROUNDING),
        Stroke::new(
            1.0,
            if d.typing {
                FOCUS
            } else if bad {
                BAD_EDGE
            } else {
                mix(EDGE, TEXT_DIM, hover)
            },
        ),
        StrokeKind::Inside,
    );
    let response = ui.put(
        // Inset rather than a widget margin, for Save-as's reason: `ui::put`
        // justifies the widget into its rect, and a margin inside a justified
        // field is one the text can be pushed back through.
        field.shrink2(Vec2::new(9.0, 0.0)),
        egui::TextEdit::singleline(&mut d.range)
            .id_salt("print-range")
            .font(FontId::proportional(13.0))
            .vertical_align(egui::Align::Center)
            .margin(egui::Margin::ZERO)
            .frame(egui::Frame::NONE)
            .hint_text("1-3,5")
            .desired_width(f32::INFINITY),
    );
    if d.typing {
        if !response.has_focus() {
            response.request_focus();
        }
    } else if response.has_focus() {
        response.surrender_focus();
    }
}

/// A cycler: one plate, an arrow at each end, and the value between them.
fn draw_cycler(
    painter: &Painter,
    ctrl: Rect,
    d: &PrintDialog,
    stop: Stop,
    focused: bool,
    hovers: &Hovers,
) {
    painter.rect_filled(ctrl, CornerRadius::same(SEG_ROUNDING), PLATE);
    let (left, right) = arrows(ctrl);
    for (cell, delta) in [(left, -1), (right, 1)] {
        let live = d.can_step(stop, delta);
        let key = Hit::ExportRow(hover_id(Target::Step(stop, delta)));
        let (hover, press) = match live {
            true => (hovers.hover(key), hovers.press(key)),
            false => (0.0, 0.0),
        };
        let r = pressed_rect(cell.shrink(2.0), press);
        if hover > 0.0 {
            painter.rect_filled(
                r,
                CornerRadius::same(5),
                Color32::from_rgba_unmultiplied(255, 255, 255, (22.0 * hover) as u8),
            );
        }
        hovers.ripple(painter, key, r, 5);
        // A chevron drawn rather than typed, so it sits on the centre line
        // whatever the font thinks a `‹` is.
        let c = r.center();
        let (dx, dy) = (3.0 * delta as f32, 4.5);
        let ink = match live {
            true => mix(TEXT_DIM, TEXT, hover),
            false => INERT,
        };
        painter.line_segment(
            [egui::pos2(c.x - dx, c.y - dy), egui::pos2(c.x + dx, c.y)],
            Stroke::new(1.4, ink),
        );
        painter.line_segment(
            [egui::pos2(c.x + dx, c.y), egui::pos2(c.x - dx, c.y + dy)],
            Stroke::new(1.4, ink),
        );
    }
    let (value, note) = d.cycler_text(stop);
    let room = ctrl.width() - ARROW_W * 2.0;
    let note = note.map(|n| format!(" · {n}"));
    let note_w = note
        .as_deref()
        .map(|n| text_width(painter, n, FONT_SIZE))
        .unwrap_or(0.0);
    let value = elide(painter, &value, FONT_SIZE, room - note_w);
    let value_w = text_width(painter, &value, FONT_SIZE);
    let x = ctrl.center().x - (value_w + note_w) / 2.0;
    painter.text(
        egui::pos2(x, ctrl.center().y),
        Align2::LEFT_CENTER,
        &value,
        FontId::proportional(FONT_SIZE),
        TEXT,
    );
    if let Some(note) = note {
        painter.text(
            egui::pos2(x + value_w, ctrl.center().y),
            Align2::LEFT_CENTER,
            note,
            FontId::proportional(FONT_SIZE),
            TEXT_DIM,
        );
    }
    painter.rect_stroke(
        ctrl,
        CornerRadius::same(SEG_ROUNDING),
        Stroke::new(1.0, if focused { FOCUS } else { EDGE }),
        StrokeKind::Inside,
    );
}

/// A segmented picker — Save-as's, trimmed to what this card uses: one
/// outline round the group, a filled selection, a hairline between neighbours.
fn draw_seg(
    painter: &Painter,
    strip: Rect,
    labels: &[String],
    selected: usize,
    focused: bool,
    stop: Stop,
    hovers: &Hovers,
) {
    painter.rect_filled(strip, CornerRadius::same(SEG_ROUNDING), PLATE);
    for (i, cell) in cells(strip, labels.len()).iter().enumerate() {
        let on = i == selected;
        let key = Hit::ExportRow(hover_id(Target::Seg(stop, i)));
        let (hover, press) = (hovers.hover(key), hovers.press(key));
        let r = pressed_rect(cell.shrink(2.0), press);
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
        // Never beside the filled one, where a divider touching a selection
        // reads as part of it.
        if i > 0 && !on && i != selected + 1 {
            painter.line_segment(
                [
                    egui::pos2(cell.left(), cell.top() + 7.0),
                    egui::pos2(cell.left(), cell.bottom() - 7.0),
                ],
                Stroke::new(1.0, Color32::from_rgb(47, 53, 73)),
            );
        }
        painter.text(
            r.center(),
            Align2::CENTER_CENTER,
            labels.get(i).map(String::as_str).unwrap_or_default(),
            FontId::proportional(FONT_SIZE),
            if on { TEXT } else { mix(TEXT_DIM, TEXT, hover) },
        );
    }
    painter.rect_stroke(
        strip,
        CornerRadius::same(SEG_ROUNDING),
        Stroke::new(1.0, if focused { FOCUS } else { EDGE }),
        StrokeKind::Inside,
    );
}

/// Enter's job, as a thing you can click. Greyed while Enter would do
/// nothing, so the button and the key never disagree.
fn draw_button(painter: &Painter, rect: Rect, d: &PrintDialog, hovers: &Hovers) {
    let ready = d.ready();
    let key = Hit::ExportRow(hover_id(Target::Print));
    let (hover, press) = match ready {
        true => (hovers.hover(key), hovers.press(key)),
        false => (0.0, 0.0),
    };
    let r = pressed_rect(rect, press);
    let fill = match ready {
        true => {
            let dim = 0.82 + 0.18 * hover;
            Color32::from_rgb(
                (ACCENT.r() as f32 * dim) as u8,
                (ACCENT.g() as f32 * dim) as u8,
                (ACCENT.b() as f32 * dim) as u8,
            )
        }
        false => PLATE,
    };
    painter.rect_filled(r, CornerRadius::same(BTN_ROUNDING), fill);
    hovers.ripple(painter, key, r, BTN_ROUNDING);
    if d.focus == Stop::Print {
        // Outside the fill: a focus line inside a solid block of colour is a
        // focus line nobody can see.
        painter.rect_stroke(
            r.expand(2.5),
            CornerRadius::same(BTN_ROUNDING + 2),
            Stroke::new(1.0, if ready { ACCENT } else { FOCUS }),
            StrokeKind::Outside,
        );
    }
    painter.text(
        r.center(),
        Align2::CENTER_CENTER,
        "Print",
        FontId::proportional(13.0),
        match ready {
            true => Color32::from_rgb(22, 22, 30),
            false => INERT,
        },
    );
}

/// `text`, cut short with an ellipsis to fit `max` points.
fn elide(painter: &Painter, text: &str, size: f32, max: f32) -> String {
    if text_width(painter, text, size) <= max {
        return text.to_string();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while chars.pop().is_some() {
        let cut: String = chars.iter().collect::<String>() + "…";
        if text_width(painter, &cut, size) <= max {
            return cut;
        }
    }
    "…".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// A card whose CUPS answers are supplied by the test instead of a
    /// thread: the real `open` asks this machine's scheduler, and what the
    /// card *does* with an answer must not depend on what printers the
    /// machine running the tests happens to have.
    fn card(pdf: Option<(usize, usize)>) -> PrintDialog {
        let (tx, rx) = mpsc::channel();
        PrintDialog {
            name: "doc.pdf".into(),
            pdf,
            printers: None,
            printer: 0,
            options: Vec::new(),
            asked: Vec::new(),
            option_errors: Vec::new(),
            focus: Stop::Printer,
            copies: 1,
            pages: Pages::All,
            range: String::new(),
            typing: false,
            paper: 0,
            orientation: Orientation::Auto,
            fit: false,
            colour: true,
            duplex: 0,
            quality: 0,
            tx,
            rx,
            waker: Arc::new(|| {}),
        }
    }

    fn brother() -> Vec<Printer> {
        cups::parse_lpstat("printer brother is idle.  enabled since Thu 01 Oct 2026 03:34:00 PM CDT\nno system default destination\n")
    }

    /// The real `lpoptions -p brother -l`.
    fn brother_options() -> Vec<PrinterOption> {
        cups::parse_lpoptions(
            "PageSize/Media Size: 195x270mm 210x270mm 215x345mm 3x5 A4 A5 A6 B5 B6 Env10 EnvC5 EnvDL EnvMonarch Executive FanFoldGermanLegal ISOB5 Legal *Letter Oficio Custom.WIDTHxHEIGHT\n\
cupsPrintQuality/cupsPrintQuality: Draft *Normal High\n\
ColorModel/Output Mode: *Gray\n\
Duplex/Duplex: *None DuplexNoTumble DuplexTumble\n",
        )
    }

    /// Answer the card the way the thread would.
    fn answer(d: &mut PrintDialog, printers: Vec<Printer>, options: Vec<PrinterOption>) {
        let name = printers.first().map(|p| p.name.clone()).unwrap_or_default();
        let _ = d.tx.send(Answer::Printers(Ok(printers)));
        let _ = d.tx.send(Answer::Options(name, Ok(options)));
        assert!(d.poll());
    }

    #[test]
    fn nothing_prints_until_cups_has_answered() {
        let mut d = card(Some((3, 0)));
        assert!(d.stops().is_empty());
        assert!(!d.ready());
        assert!(d.request().is_none());
        assert!(!d.poll(), "nothing has arrived");
        answer(&mut d, brother(), brother_options());
        assert!(d.ready());
    }

    #[test]
    fn no_printers_is_a_card_with_no_rows() {
        let mut d = card(None);
        let _ = d.tx.send(Answer::Printers(Ok(Vec::new())));
        assert!(d.poll());
        assert!(d.stops().is_empty());
        assert!(d.request().is_none());
    }

    /// The brother: a grey-only laser with a duplexer and three qualities. A
    /// three-page PDF gets every row but Colour.
    #[test]
    fn a_pdf_on_the_brother_has_the_rows_it_needs_and_no_others() {
        let mut d = card(Some((3, 1)));
        answer(&mut d, brother(), brother_options());
        assert_eq!(
            d.stops(),
            vec![
                Stop::Printer,
                Stop::Copies,
                Stop::Pages,
                Stop::Paper,
                Stop::Orientation,
                Stop::Scale,
                Stop::Duplex,
                Stop::Quality,
                Stop::Print,
            ]
        );
        // A picture: no pages to pick and nothing to scale but to fit.
        let mut d = card(None);
        answer(&mut d, brother(), brother_options());
        assert!(!d.stops().contains(&Stop::Pages));
        assert!(!d.stops().contains(&Stop::Scale));
        // A one-page PDF has no page to choose between.
        let mut d = card(Some((1, 0)));
        answer(&mut d, brother(), brother_options());
        assert!(!d.stops().contains(&Stop::Pages));
        assert!(d.stops().contains(&Stop::Scale));
    }

    /// The defaults are the driver's stars, and only the starred things that
    /// are choices go into the request.
    #[test]
    fn the_request_starts_on_the_drivers_defaults() {
        let mut d = card(Some((3, 0)));
        answer(&mut d, brother(), brother_options());
        let req = d.request().expect("ready");
        assert_eq!(req.printer, "brother");
        assert_eq!(req.copies, 1);
        assert_eq!(req.pages, None);
        assert_eq!(req.page_size.as_deref(), Some("Letter"));
        assert_eq!(req.orientation, Orientation::Auto);
        // Actual size: a PDF is laid out for its paper already.
        assert!(!req.fit_to_page);
        // Grey is the only mode, so nothing is said about it — and the pages
        // are drawn grey, which is all it can print.
        assert_eq!(req.color_model, None);
        assert!(req.grey);
        assert_eq!(req.duplex.as_deref(), Some("None"));
        assert_eq!(req.quality.as_deref(), Some("Normal"));
        assert_eq!(req.title, "doc.pdf");
    }

    #[test]
    fn a_range_is_validated_and_sent_without_its_spaces() {
        let mut d = card(Some((3, 0)));
        answer(&mut d, brother(), brother_options());
        d.focus = Stop::Pages;
        d.step_value(1); // This page
        assert_eq!(d.request().and_then(|r| r.pages).as_deref(), Some("1"));
        d.step_value(1); // Range — and into the field
        assert_eq!(d.pages, Pages::Range);
        assert!(d.typing, "choosing a range is starting to type one");
        // An empty range is not "all of them": Enter waits.
        assert!(d.error().is_some());
        assert!(!d.ready());
        d.range = "1, 3".into();
        assert_eq!(d.request().and_then(|r| r.pages).as_deref(), Some("1,3"));
        d.range = "2-9".into();
        assert!(d.error().is_some_and(|e| e.contains("no page 9")));
        assert!(d.request().is_none());
    }

    #[test]
    fn this_page_is_the_page_on_screen_counted_from_one() {
        let mut d = card(Some((3, 2)));
        answer(&mut d, brother(), brother_options());
        d.press(Target::Seg(Stop::Pages, 1));
        assert_eq!(d.request().and_then(|r| r.pages).as_deref(), Some("3"));
    }

    /// `→` past Range goes into the field; `↓` comes back out of it.
    #[test]
    fn the_field_is_entered_from_its_row_and_left_by_walking_on() {
        let mut d = card(Some((3, 0)));
        answer(&mut d, brother(), brother_options());
        d.set_range("1-2".into());
        assert!(!d.typing);
        d.step_value(1);
        assert!(d.typing);
        d.step_focus(1);
        assert!(!d.typing);
        assert_eq!(d.focus, Stop::Paper);
    }

    #[test]
    fn copies_stop_at_their_ends() {
        let mut d = card(None);
        answer(&mut d, brother(), brother_options());
        d.focus = Stop::Copies;
        d.step_value(-1);
        assert_eq!(d.copies, 1);
        assert!(!d.can_step(Stop::Copies, -1), "a dead arrow does not light");
        d.copies = 99;
        d.step_value(1);
        assert_eq!(d.copies, 99);
    }

    #[test]
    fn the_walk_wraps_at_both_ends() {
        let mut d = card(None);
        answer(&mut d, brother(), brother_options());
        assert_eq!(d.focus, Stop::Printer);
        d.step_focus(-1);
        assert_eq!(d.focus, Stop::Print);
        d.step_focus(1);
        assert_eq!(d.focus, Stop::Printer);
    }

    /// A colour printer: the row appears, defaults to the driver's colour
    /// mode, and greyscale sends `Gray`.
    #[test]
    fn a_colour_printer_offers_colour_and_greyscale() {
        let mut d = card(None);
        let options = cups::parse_lpoptions("ColorModel/Output Mode: Gray *RGB\n");
        answer(&mut d, brother(), options);
        assert!(d.stops().contains(&Stop::Colour));
        assert_eq!(
            d.request().and_then(|r| r.color_model).as_deref(),
            Some("RGB")
        );
        assert_eq!(d.request().map(|r| r.grey), Some(false));
        d.press(Target::Seg(Stop::Colour, 1));
        assert_eq!(
            d.request().and_then(|r| r.color_model).as_deref(),
            Some("Gray")
        );
        assert_eq!(d.request().map(|r| r.grey), Some(true));
    }

    /// A second printer's options are its own: switching resets the
    /// printer-specific choices to *its* stars once they arrive, and the rows
    /// that depend on them wait for them.
    #[test]
    fn switching_printers_waits_for_and_then_wears_the_new_ones_defaults() {
        let mut d = card(None);
        let two = cups::parse_lpstat(
            "printer brother is idle.  enabled since x\nprinter office disabled since y -\nsystem default destination: brother\n",
        );
        answer(&mut d, two, brother_options());
        assert_eq!(d.printer_name(), Some("brother"));
        d.focus = Stop::Paper;
        d.step_value(1); // Oficio
                         // Stand-in for the thread `step_printer` would start: the name is
                         // recorded as asked, so pretend the answer came from there.
        d.asked.push("office".into());
        d.focus = Stop::Printer;
        d.step_value(1);
        assert_eq!(d.printer_name(), Some("office"));
        assert_eq!(d.cycler_text(Stop::Printer).1.as_deref(), Some("stopped"));
        assert!(!d.ready(), "the office printer's options are on their way");
        assert!(!d.stops().contains(&Stop::Paper));
        let _ = d.tx.send(Answer::Options(
            "office".into(),
            Ok(cups::parse_lpoptions("PageSize/Media Size: Letter *A4\n")),
        ));
        assert!(d.poll());
        assert_eq!(d.request().and_then(|r| r.page_size).as_deref(), Some("A4"));
        // …and back: the brother's options are kept, and so are its stars.
        d.step_value(1);
        assert_eq!(
            d.request().and_then(|r| r.page_size).as_deref(),
            Some("Letter")
        );
    }

    /// A printer whose settings could not be read still prints, on its own
    /// defaults, and the footnote says so — for that printer, not the card:
    /// one that answered goes back to the usual hint. A range error still
    /// comes first.
    #[test]
    fn a_printer_whose_settings_could_not_be_read_prints_on_its_defaults() {
        let mut d = card(Some((3, 0)));
        let two = cups::parse_lpstat(
            "printer brother is idle.  enabled since x\nprinter office is idle.  enabled since y\n",
        );
        answer(&mut d, two, brother_options());
        assert_eq!(d.footnote(), None, "a ready card says nothing");
        // Stand-in for the thread `step_printer` would start, as above.
        d.asked.push("office".into());
        d.step_value(1);
        assert_eq!(d.printer_name(), Some("office"));
        let _ = d.tx.send(Answer::Options(
            "office".into(),
            Err("Unable to get PPD file for office".into()),
        ));
        assert!(d.poll());
        assert!(d.ready(), "an unread printer still prints");
        let req = d.request().expect("ready");
        assert_eq!(req.printer, "office");
        assert_eq!(req.page_size, None, "nothing is said for it");
        assert_eq!(
            d.footnote(),
            Some((
                "Couldn't read office's settings — printing on its defaults".to_string(),
                TEXT_DIM
            ))
        );
        assert!(!req.grey, "an unread printer is drawn for in colour");
        d.step_value(1);
        assert_eq!(d.printer_name(), Some("brother"));
        assert_eq!(d.footnote(), None);
        // Back on the unread one, a page that is not there outranks it.
        d.step_value(1);
        d.set_range("9".into());
        assert_eq!(d.footnote().map(|(_, c)| c), Some(DANGER));
    }

    /// A greyed button is not a target, so it neither lights nor shows the
    /// pointing hand; a ready one is.
    #[test]
    fn the_button_is_a_target_only_when_it_would_print() {
        let mut d = card(Some((3, 0)));
        answer(&mut d, brother(), brother_options());
        let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0));
        let button = layout(area, &d).button.expect("a button");
        assert_eq!(hit(area, &d, button.center()), Some(Target::Print));
        d.set_range(String::new());
        assert!(!d.ready());
        let button = layout(area, &d).button.expect("a button");
        assert_eq!(hit(area, &d, button.center()), None);
        assert!(covers(area, &d, button.center()), "still the card's");
    }

    /// Every target has a hover key of its own, so two segments never light
    /// together.
    #[test]
    fn hover_keys_do_not_collide() {
        let mut keys = Vec::new();
        for stop in [
            Stop::Printer,
            Stop::Copies,
            Stop::Pages,
            Stop::Paper,
            Stop::Orientation,
            Stop::Scale,
            Stop::Colour,
            Stop::Duplex,
            Stop::Quality,
        ] {
            match stop.cycles() {
                true => {
                    keys.push(hover_id(Target::Step(stop, -1)));
                    keys.push(hover_id(Target::Step(stop, 1)));
                }
                false => (0..4).for_each(|i| keys.push(hover_id(Target::Seg(stop, i)))),
            }
        }
        keys.push(hover_id(Target::Range));
        keys.push(hover_id(Target::Print));
        keys.push(hover_id(Target::Close));
        let n = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), n);
    }

    /// The tallest card there is fits the viewer's own window with room
    /// round it, and every row is a target where it is drawn.
    #[test]
    fn the_tallest_card_fits_the_window_and_its_rows_are_hit_where_drawn() {
        let mut d = card(Some((3, 0)));
        let options = cups::parse_lpoptions(
            "PageSize/Media Size: Letter *A4\nColorModel/Output Mode: Gray *RGB\nDuplex/Duplex: *None DuplexNoTumble DuplexTumble\ncupsPrintQuality/cupsPrintQuality: Draft *Normal High\n",
        );
        // Two printers, so the printer row's arrows are live too.
        let two = cups::parse_lpstat(
            "printer brother is idle.  enabled since x\nprinter office is idle.  enabled since y\n",
        );
        answer(&mut d, two, options);
        assert_eq!(d.stops().len(), 10, "every row");
        let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0));
        let l = layout(area, &d);
        assert!(
            l.panel.height() < area.height() - 40.0,
            "{}",
            l.panel.height()
        );
        for (stop, ctrl) in &l.rows {
            let t = hit(area, &d, ctrl.right_center() - Vec2::new(4.0, 0.0));
            assert_eq!(t.and_then(Target::stop), Some(*stop), "{stop:?}");
        }
        let button = l.button.expect("a button");
        assert_eq!(hit(area, &d, button.center()), Some(Target::Print));
        // The button sits in the card's corner with the card's padding all
        // round it — the condition the concentric corners depend on.
        assert!((l.panel.bottom() - button.bottom() - PAD).abs() < 0.01);
        assert!((button.left() - l.panel.left() - PAD).abs() < 0.01);
    }

    /// The ✕ is a target with a little grace round it, on a card with rows
    /// and on one still looking for printers, and pressing it moves no focus.
    #[test]
    fn the_close_button_is_hit_where_it_is_drawn() {
        let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0));
        let mut d = card(Some((3, 0)));
        let looking = layout(area, &d).close;
        assert_eq!(hit(area, &d, looking.center()), Some(Target::Close));
        answer(&mut d, brother(), brother_options());
        let l = layout(area, &d);
        assert_eq!(hit(area, &d, l.close.center()), Some(Target::Close));
        let grace = l.close.left_top() - Vec2::splat(CLOSE_GRAB - 1.0);
        assert_eq!(hit(area, &d, grace), Some(Target::Close));
        assert!(l.panel.contains_rect(l.close));
        // In the card's corner with the card's padding round it.
        assert!((l.panel.right() - l.close.right() - PAD).abs() < 0.01);
        d.focus = Stop::Duplex;
        d.press(Target::Close);
        assert_eq!(d.focus, Stop::Duplex);
    }

    /// Choosing Range does not move the segments the pointer just pressed.
    #[test]
    fn the_range_field_does_not_move_the_segments() {
        let mut d = card(Some((3, 0)));
        answer(&mut d, brother(), brother_options());
        let area = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(875.0, 600.0));
        let pages = |d: &PrintDialog| {
            layout(area, d)
                .rows
                .iter()
                .find(|(s, _)| *s == Stop::Pages)
                .map(|(_, r)| *r)
        };
        let before = pages(&d);
        d.press(Target::Seg(Stop::Pages, 2));
        assert_eq!(pages(&d), before);
        let l = layout(area, &d);
        let field = l.field.expect("the field shows");
        assert_eq!(hit(area, &d, field.center()), Some(Target::Range));
    }
}
