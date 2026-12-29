//! AcroForm fields: reading them off a page, and filling them in (§6 M8).
//!
//! A form field is not a mark somebody made on a document — it is a hole its
//! author left, with a name, a shape and a type, and filling one in is
//! answering a question the document asked. So none of this goes anywhere near
//! [`crate::edit::AnnotOp`]: a fill names a *field* and carries a value, and
//! the value is written into the field the author made rather than painted over
//! the top of it. That is what makes a filled form still a form — the next
//! reader's software can still find the answers by name.
//!
//! **XFA is permanently out of scope** (§6 M8). An XFA document is an XML form
//! wearing a PDF as a coat, and reading it is a second implementation of a
//! second format; `PdfFormType::XfaFull`/`XfaForeground` are recognized only so
//! that the viewer can decline them by name instead of filling in the paper
//! backdrop nobody looks at.
//!
//! ## The spike, and what it decided (§6 M8's first task)
//!
//! The question was how to set a value such that it *renders* — in pdfium and
//! in a second viewer — after the file is saved. A form field's value lives in
//! its `/V` entry, but no viewer draws `/V`: what is drawn is the field's
//! **appearance stream**, a little piece of page content pdfium regenerates
//! from the value. Setting `/V` without regenerating the appearance produces a
//! file that is filled in and looks blank, which is the worst of both.
//!
//! Two routes were tried against a real file, checked in **poppler**:
//!
//! 1. **`FPDFAnnot_SetStringValue` on `/V`** — which is what pdfium-render's
//!    `PdfFormTextField::set_value` does. It works for **text fields**, because
//!    a widget whose appearance is missing has it regenerated the moment the
//!    form-fill environment loads the page, and rendering the page once is
//!    enough to make that happen. It **cannot** do a checkbox, a radio button
//!    or a combo box: the on/off state of a button lives in `/AS`, which must
//!    be a PDF *name*, and `FPDFAnnot_SetStringValue` can only write a
//!    *string*. The file that comes out has `/AS (/Yes)` where `/AS /Yes` was
//!    meant, and poppler says so out loud: "Invalid or missing AS value".
//! 2. **The form-fill event machinery** — `FORM_SetFocusedAnnot`,
//!    `FORM_SelectAllText`, `FORM_ReplaceSelection`, `FORM_OnLButtonDown`/`Up`,
//!    `FORM_SetIndexSelected`, `FORM_ForceToKillFocus`. This is pdfium
//!    pretending a person is at the keyboard, and it is the only route that
//!    goes through the same code a viewer's own form filling does: every one of
//!    them ends in `ResetAppearance`, so the value, the state **and** the
//!    appearance all land together.
//!
//! Route 2 is what this module takes, for every field type, so that one
//! mechanism answers for all of them.
//!
//! ## The list box, which is a combo box with more than one answer
//!
//! `FORM_SetIndexSelected` is pdfium's own door for both kinds of choice
//! field, and its contract says the difference out loud: a combo box holds one
//! value that cannot be deselected, a single-select list box deselects
//! whatever was chosen before, and a **multi-select** list box takes each row
//! independently. So a list box needs nothing new from the library — it needs
//! the answer to be a *set* rather than a single index, which is what
//! [`FillValue::Choices`] is, and it needs the rows that are already on to be
//! read first, which is what `FORM_IsIndexSelected` is for: writing a set is
//! turning each row that disagrees with it, and turning nothing else.
//!
//! ## Why there is `unsafe` here, and nowhere else in the tree
//!
//! pdfium-render 0.9.3 reads forms and does not fill them. `PdfForm` exists but
//! its `FPDF_FORMHANDLE` is crate-private, there is no wrapper over any `FORM_*`
//! function, and the value setters it does expose are the ones the spike ruled
//! out above. The raw bindings are public — `PdfiumLibraryBindings` and every
//! `FPDF_*` handle type are in the prelude — so the whole of the fill is
//! twenty-odd FFI calls in [`apply_to_file`], against handles this module
//! creates and destroys itself. Nothing raw escapes it.
//!
//! **Reading** needs none of that: pdfium-render's own `PdfFormField` gives the
//! type, the name, the rectangle, the current value and a combo's options, so
//! [`read`] is ordinary safe Rust over an already-open document.
//!
//! ## Threading
//!
//! Everything here is inside pdfium and therefore has to happen inside
//! `vector::pdf::lock()` — see that module for why the crate's own
//! `thread_safe` feature is not enough. **Neither function here takes the lock
//! itself**, because the mutex is not reentrant and both callers already hold
//! it: [`read`] is called from `PdfDoc::fields` on the vector worker, and
//! [`apply_to_file`] from `pdfsave::save`, which holds it for the whole save.

use std::os::raw::{c_int, c_ulong, c_void};
use std::path::Path;

use pdfium_render::prelude::{
    PdfDocument, PdfFormFieldCommon, PdfFormFieldOptions, PdfFormFieldType, PdfFormType,
    PdfPageAnnotationCommon, PdfiumLibraryBindings, PdfiumLibraryBindingsAccessor, FPDF_ANNOTATION,
    FPDF_DOCUMENT, FPDF_FILEWRITE, FPDF_FORMFILLINFO, FPDF_FORMHANDLE, FPDF_PAGE, FPDF_WIDESTRING,
    FS_RECTF,
};

use crate::edit::{Fill, FillValue, Rect};
use crate::{DocError, Result};

/// What kind of question a field asks. pdfium's own eight, minus the two that
/// are not questions — a push button does something instead of holding a value,
/// and a signature field is M9's — folded into [`FieldKind::Other`], which the
/// app knows to leave alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// A line (or a box) to type into.
    Text,
    /// One box, on or off, answering for itself.
    Checkbox,
    /// One of a group, where choosing one clears the others.
    Radio,
    /// A drop-down: choose one of the author's options.
    Combo,
    /// A list box: the author's options, shown in place rather than dropped
    /// down, and answered by one of them or — where the author allowed it — by
    /// several at once.
    List,
    /// A push button, a signature, or something pdfium could not name.
    Other,
}

impl FieldKind {
    /// Can the viewer answer this one? A control it cannot fill is still worth
    /// knowing about — it is drawn, and it must not be *hovered* as though it
    /// could be clicked.
    pub fn is_fillable(self) -> bool {
        matches!(
            self,
            FieldKind::Text
                | FieldKind::Checkbox
                | FieldKind::Radio
                | FieldKind::Combo
                | FieldKind::List
        )
    }

    /// Is this one answered by pressing it rather than by typing into it?
    pub fn is_toggle(self) -> bool {
        matches!(self, FieldKind::Checkbox | FieldKind::Radio)
    }
}

/// One widget on one page: everything the app needs to draw it, hit-test it and
/// say what filling it would mean.
///
/// **Identity is `(page, index)`**, not the name. A name is not unique — every
/// button of a radio group shares one, which is exactly how a group is spelled
/// in a PDF — and the index of a widget annotation on its page is stable for as
/// long as the file is: it is the position in the page's own `/Annots` array,
/// which is what both the reader and the writer walk.
#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub page: usize,
    /// The widget's index in its page's annotation list.
    pub index: usize,
    /// The field's name — shared by a radio group, and shown to nobody. It is
    /// here for the log and for the tests, which is what a name is for.
    pub name: String,
    pub kind: FieldKind,
    /// The widget's rectangle in **page points, y-down from the page's
    /// top-left** — the space the viewer draws a page in and the space
    /// `crate::pdfsave::Frame` flips at the save boundary. A field that arrived
    /// in pdfium's y-up space would be the one bug nobody notices until the
    /// editor opens at the bottom of the page.
    pub rect: Rect,
    /// The value the file already carries — what is on screen before anybody
    /// touches it.
    pub value: String,
    /// For a checkbox or a radio button, whether it is set.
    pub checked: bool,
    /// A combo's or a list's options, in the author's order.
    pub options: Vec<String>,
    /// Which of those options a **list box** is holding, by index. A list box
    /// is the one field that can be answered more than once at a time, so its
    /// answer is a set and not a value; a combo's single answer is its
    /// [`Field::value`], which names the option that carries that label.
    pub selected: Vec<usize>,
    /// The author let this list box hold more than one answer at once.
    pub multiselect: bool,
    /// Does this text field take more than one line?
    pub multiline: bool,
    /// The author said this one is not to be answered.
    pub read_only: bool,
}

impl Field {
    /// Is this one the viewer offers to fill? Read-only fields are drawn and
    /// never opened: the document says they are not a question.
    pub fn is_fillable(&self) -> bool {
        self.kind.is_fillable() && !self.read_only
    }
}

/// Every fillable widget in `document`, page by page.
///
/// Returns an empty list for a document with no AcroForm and for an **XFA**
/// one, which is out of scope for good (§6 M8): filling the static backdrop of
/// an XFA form writes values nothing will ever read.
pub fn read(document: &PdfDocument) -> Vec<Field> {
    let Some(form) = document.form() else {
        return Vec::new();
    };
    match form.form_type() {
        PdfFormType::Acrobat => {}
        other => {
            log::info!("pdf form: {other:?} is not fillable here");
            return Vec::new();
        }
    }
    let mut out = Vec::new();
    let pages = document.pages();
    for page_index in 0..pages.len() {
        let Ok(page) = pages.get(page_index) else {
            continue;
        };
        // Page points, y-down from the top-left of the page's own box — the
        // same frame every mark on this document is stored in.
        let frame = crate::pdfsave::frame_of(&page);
        let annots = page.annotations();
        for index in 0..annots.len() {
            let Ok(annot) = annots.get(index) else {
                continue;
            };
            let Some(field) = annot.as_form_field() else {
                continue;
            };
            let kind = match field.field_type() {
                PdfFormFieldType::Text => FieldKind::Text,
                PdfFormFieldType::Checkbox => FieldKind::Checkbox,
                PdfFormFieldType::RadioButton => FieldKind::Radio,
                PdfFormFieldType::ComboBox => FieldKind::Combo,
                PdfFormFieldType::ListBox => FieldKind::List,
                _ => FieldKind::Other,
            };
            let Ok(bounds) = annot.bounds() else { continue };
            let top_left = frame.to_viewer(bounds.left().value, bounds.top().value);
            let bottom_right = frame.to_viewer(bounds.right().value, bounds.bottom().value);
            let (value, checked, options, multiline) = match &kind {
                FieldKind::Text => {
                    let text = field.as_text_field();
                    (
                        text.and_then(|f| f.value())
                            .map(one_line_ending)
                            .unwrap_or_default(),
                        false,
                        Vec::new(),
                        text.is_some_and(|f| f.is_multiline()),
                    )
                }
                FieldKind::Checkbox | FieldKind::Radio => {
                    (String::new(), is_on(field), Vec::new(), false)
                }
                FieldKind::Combo => {
                    let combo = field.as_combo_box_field();
                    (
                        combo.and_then(|f| f.value()).unwrap_or_default(),
                        false,
                        combo.map(|f| labels(f.options())).unwrap_or_default(),
                        false,
                    )
                }
                FieldKind::List => {
                    let list = field.as_list_box_field();
                    (
                        list.and_then(|f| f.value()).unwrap_or_default(),
                        false,
                        list.map(|f| labels(f.options())).unwrap_or_default(),
                        false,
                    )
                }
                FieldKind::Other => (String::new(), false, Vec::new(), false),
            };
            // A list box's answer, which is the one answer in a form that can
            // be several things at once — read separately from the value above
            // because the value is only ever the first of them.
            let (selected, multiselect) = match (&kind, field.as_list_box_field()) {
                (FieldKind::List, Some(list)) => (chosen(list.options()), list.is_multiselect()),
                _ => (Vec::new(), false),
            };
            out.push(Field {
                page: page_index as usize,
                index,
                name: field.name().unwrap_or_default(),
                kind,
                rect: Rect::from_corners(top_left, bottom_right),
                value,
                checked,
                options,
                selected,
                multiselect,
                multiline,
                read_only: field.is_read_only(),
            });
        }
    }
    out
}

/// pdfium writes a multi-line field's rows separated by CRLF and reads them
/// back the same way, which is the PDF convention and not the app's: every
/// string in the viewer breaks on `\n` alone. Normalizing here rather than at
/// each reader is what stops a carriage return being typed into an editor,
/// saved, and read back as a second one.
fn one_line_ending(s: String) -> String {
    match s.contains('\r') {
        true => s.replace("\r\n", "\n").replace('\r', "\n"),
        false => s,
    }
}

/// Is this button set?
///
/// **From the widget's own appearance state**, `/AS`, and not from pdfium-render's
/// `is_checked()`. A button's on-state is named by its author — `/Yes`, `/Basic`,
/// `/1`, anything but the one reserved name — and the only universal fact is
/// that `/Off` is off. The crate's own answer compares the *group's* value with
/// this widget's appearance and so reports **every** button of an unanswered
/// radio group as checked, which would draw a form with all of its choices made.
/// Its type-specific answer is kept as the fallback for a widget with no
/// appearance state at all, which is a form nobody has ever drawn.
fn is_on(field: &pdfium_render::prelude::PdfFormField) -> bool {
    match field.appearance_stream() {
        Some(state) => state.trim_start_matches('/') != "Off",
        None => match field {
            pdfium_render::prelude::PdfFormField::Checkbox(f) => f.is_checked().unwrap_or(false),
            pdfium_render::prelude::PdfFormField::RadioButton(f) => f.is_checked().unwrap_or(false),
            _ => false,
        },
    }
}

/// The author's options, in the author's order — a combo's and a list's are
/// the same collection and are read the same way.
fn labels(options: &PdfFormFieldOptions) -> Vec<String> {
    options
        .iter()
        .map(|o| o.label().cloned().unwrap_or_default())
        .collect()
}

/// Which of them are on, by index. Indices rather than labels for the reason
/// [`choose`] gives: two options may carry the same words.
fn chosen(options: &PdfFormFieldOptions) -> Vec<usize> {
    options
        .iter()
        .filter(|o| o.is_set())
        .map(|o| o.index())
        .collect()
}

// ── Filling ────────────────────────────────────────────────────────────────

/// Apply `fills` to `source` and write the result to `dest`.
///
/// **The caller holds `vector::pdf::lock()`** — see the module docs. Nothing
/// here takes it, and taking it here would deadlock the save it is part of.
///
/// The document is loaded, filled and saved entirely inside this call; no
/// handle survives it.
#[allow(unsafe_code)]
pub fn apply_to_file(source: &Path, dest: &Path, fills: &[Fill]) -> Result<()> {
    if fills.is_empty() {
        return Err(DocError::Decode("pdf form: nothing to fill".into()));
    }
    let bindings = bindings()?;
    let path = source
        .to_str()
        .ok_or_else(|| DocError::Decode("pdf form: path is not utf-8".into()))?;
    let document = unsafe { bindings.FPDF_LoadDocument(path, None) };
    if document.is_null() {
        return Err(DocError::Decode(
            "pdf form: cannot open the document".into(),
        ));
    }
    let result = fill_and_save(bindings, document, dest, fills);
    unsafe { bindings.FPDF_CloseDocument(document) };
    result
}

/// The body of [`apply_to_file`], separated so the document is closed on every
/// path out of it including the failing ones.
#[allow(unsafe_code)]
fn fill_and_save(
    bindings: &dyn PdfiumLibraryBindings,
    document: FPDF_DOCUMENT,
    dest: &Path,
    fills: &[Fill],
) -> Result<()> {
    // `FPDF_FORMFILLINFO` is a wide struct of callbacks the host application
    // would use to redraw, time and prompt — none of which exists here, so
    // every one of them is null. Zeroing it rather than naming forty `None`s
    // is deliberate: the struct grows with each pdfium release and a field list
    // would rot, while "all callbacks absent" is what zero means for every one
    // of them.
    let mut info: FPDF_FORMFILLINFO = unsafe { std::mem::zeroed() };
    info.version = 2;
    let form = unsafe { bindings.FPDFDOC_InitFormFillEnvironment(document, &mut info) };
    if form.is_null() {
        return Err(DocError::Decode(
            "pdf form: the document has no fillable form".into(),
        ));
    }
    let outcome = (|| -> Result<()> {
        let mut pages: Vec<usize> = fills.iter().map(|f| f.page).collect();
        pages.sort_unstable();
        pages.dedup();
        for page_index in pages {
            let index = c_int::try_from(page_index)
                .map_err(|_| DocError::Decode(format!("pdf form: no page {page_index}")))?;
            let page = unsafe { bindings.FPDF_LoadPage(document, index) };
            if page.is_null() {
                log::warn!("pdf form: no page {page_index} to fill");
                continue;
            }
            // The page has to be *in* the form-fill environment before any of
            // the events below mean anything: this is what builds the widgets
            // that hold the appearance streams the whole exercise is for.
            unsafe { bindings.FORM_OnAfterLoadPage(page, form) };
            for fill in fills.iter().filter(|f| f.page == page_index) {
                if let Err(e) = one(bindings, form, page, fill) {
                    // A field that has gone missing is not worth failing a save
                    // over — the rest of the answers are still answers.
                    log::warn!("pdf form: {}: {e}", fill.index);
                }
            }
            // Land whatever the last field was still holding, before the page
            // it lives on goes away.
            unsafe {
                bindings.FORM_ForceToKillFocus(form);
                bindings.FORM_OnBeforeClosePage(page, form);
                bindings.FPDF_ClosePage(page);
            }
        }
        Ok(())
    })();
    // Saved with the environment still up — the appearance streams it wrote are
    // in the document's own objects by now, and closing it first would only
    // risk losing whatever it had not flushed.
    let saved = outcome.and_then(|()| save_copy(bindings, document, dest));
    unsafe { bindings.FPDFDOC_ExitFormFillEnvironment(form) };
    saved
}

/// One field, answered the way a person at the keyboard would answer it.
#[allow(unsafe_code)]
fn one(
    bindings: &dyn PdfiumLibraryBindings,
    form: FPDF_FORMHANDLE,
    page: FPDF_PAGE,
    fill: &Fill,
) -> Result<()> {
    let index = c_int::try_from(fill.index)
        .map_err(|_| DocError::Decode(format!("no field {}", fill.index)))?;
    let annot = unsafe { bindings.FPDFPage_GetAnnot(page, index) };
    if annot.is_null() {
        return Err(DocError::Decode("the field is not on the page".into()));
    }
    let result = match &fill.value {
        FillValue::Text(text) => set_text(bindings, form, page, annot, text),
        FillValue::Toggle(on) => press(bindings, form, page, annot, *on),
        FillValue::Choice(choice) => choose(bindings, form, page, annot, *choice),
        FillValue::Choices(choices) => choose_set(bindings, form, page, annot, choices),
    };
    unsafe { bindings.FPDFPage_CloseAnnot(annot) };
    result
}

/// Type into a text field: focus it, select what is there, and replace it.
///
/// `FORM_ReplaceSelection` is the same call a keystroke ends in, so the
/// appearance stream is rebuilt from the new text — which is the whole reason
/// this route was chosen over writing `/V` (see the module docs). A **newline
/// survives** it: a multi-line field lays the string out over its rows, and a
/// single-line one flattens it, which is exactly what typing into each would
/// have done.
#[allow(unsafe_code)]
fn set_text(
    bindings: &dyn PdfiumLibraryBindings,
    form: FPDF_FORMHANDLE,
    page: FPDF_PAGE,
    annot: FPDF_ANNOTATION,
    text: &str,
) -> Result<()> {
    let wide = bindings.get_pdfium_utf16le_bytes_from_str(text);
    unsafe {
        bindings.FORM_SetFocusedAnnot(form, annot);
        bindings.FORM_SelectAllText(form, page);
        bindings.FORM_ReplaceSelection(form, page, wide.as_ptr() as FPDF_WIDESTRING);
        bindings.FORM_ForceToKillFocus(form);
    }
    Ok(())
}

/// Press a checkbox or a radio button — but only if it is not already the way
/// it is wanted.
///
/// A click is a *toggle*, and a fill is a *state*: clicking a box that is
/// already ticked would untick it, and the value the app is holding would be
/// the one thing on screen that disagreed with the file. Reading the state
/// first is what makes a fill idempotent, which is what saving the same
/// document twice needs it to be.
///
/// **A radio button is never un-pressed.** Clearing a group is a thing a PDF
/// form can express and a thing no reader expects: the widget the fill names is
/// pressed, and pdfium clears the group's other buttons itself, which is the
/// half of "radio" that makes it worth having.
#[allow(unsafe_code)]
fn press(
    bindings: &dyn PdfiumLibraryBindings,
    form: FPDF_FORMHANDLE,
    page: FPDF_PAGE,
    annot: FPDF_ANNOTATION,
    want: bool,
) -> Result<()> {
    let checked = bindings.is_true(unsafe { bindings.FPDFAnnot_IsChecked(form, annot) });
    if checked == want {
        return Ok(());
    }
    let mut rect = FS_RECTF {
        left: 0.0,
        top: 0.0,
        right: 0.0,
        bottom: 0.0,
    };
    if !bindings.is_true(unsafe { bindings.FPDFAnnot_GetRect(annot, &mut rect) }) {
        return Err(DocError::Decode("the field has no rectangle".into()));
    }
    // The middle of the widget, in the page's own y-up points — where a finger
    // would land, and the only place a click is certain to be inside it.
    let x = ((rect.left + rect.right) / 2.0) as f64;
    let y = ((rect.top + rect.bottom) / 2.0) as f64;
    unsafe {
        bindings.FORM_OnLButtonDown(form, page, 0, x, y);
        bindings.FORM_OnLButtonUp(form, page, 0, x, y);
        bindings.FORM_ForceToKillFocus(form);
    }
    Ok(())
}

/// Choose an option in a combo box, by the index of the option in the author's
/// own list — which is the only stable name a choice has, since two options may
/// carry the same label.
#[allow(unsafe_code)]
fn choose(
    bindings: &dyn PdfiumLibraryBindings,
    form: FPDF_FORMHANDLE,
    page: FPDF_PAGE,
    annot: FPDF_ANNOTATION,
    choice: usize,
) -> Result<()> {
    let index =
        c_int::try_from(choice).map_err(|_| DocError::Decode(format!("no option {choice}")))?;
    unsafe {
        bindings.FORM_SetFocusedAnnot(form, annot);
        bindings.FORM_SetIndexSelected(form, page, index, 1);
        bindings.FORM_ForceToKillFocus(form);
    }
    Ok(())
}

/// Choose in a list box, where the answer is a **set** of the author's option
/// indices — empty for a list nobody has answered, one for a single-select
/// list, and as many as the author allowed for a multi-select one.
///
/// Each row is turned only if it disagrees with the answer, which is the same
/// discipline [`press`] keeps and for the same reason: `FORM_SetIndexSelected`
/// is a *set*, not a toggle, but deselecting a row that is already off asks
/// pdfium to rebuild an appearance stream that was already right. Reading with
/// `FORM_IsIndexSelected` first is what keeps a fill idempotent.
///
/// Both calls answer for the *focused* annotation, so the focus is set once and
/// killed at the end — and the kill is what commits the field, exactly as it
/// does for typed text.
#[allow(unsafe_code)]
fn choose_set(
    bindings: &dyn PdfiumLibraryBindings,
    form: FPDF_FORMHANDLE,
    page: FPDF_PAGE,
    annot: FPDF_ANNOTATION,
    choices: &[usize],
) -> Result<()> {
    let count = unsafe { bindings.FPDFAnnot_GetOptionCount(form, annot) };
    if count < 1 {
        return Err(DocError::Decode("the field offers no options".into()));
    }
    if let Some(past) = choices.iter().find(|c| **c >= count as usize) {
        return Err(DocError::Decode(format!("no option {past}")));
    }
    unsafe { bindings.FORM_SetFocusedAnnot(form, annot) };
    for index in 0..count {
        let want = choices.contains(&(index as usize));
        let on = bindings.is_true(unsafe { bindings.FORM_IsIndexSelected(form, page, index) });
        if on != want {
            unsafe { bindings.FORM_SetIndexSelected(form, page, index, c_int::from(want)) };
        }
    }
    unsafe { bindings.FORM_ForceToKillFocus(form) };
    Ok(())
}

// ── Flattening ─────────────────────────────────────────────────────────────

/// `FPDF_FLAT_NORMALDISPLAY` — flatten for the screen rather than for a
/// printer, which is the difference between keeping a widget's on-screen
/// appearance and keeping its print appearance where a field has both.
///
/// Spelled out here because pdfium-render's `bindgen` module is private and the
/// constants are not re-exported; the values are pdfium's own
/// `public/fpdf_flatten.h`. `FLATTEN_FAIL = 0`, `FLATTEN_SUCCESS = 1`,
/// `FLATTEN_NOTHINGTODO = 2` — and *nothing to do* is a success, because a page
/// with no widgets on it is already flat.
const FLAT_NORMALDISPLAY: c_int = 0;
const FLATTEN_FAIL: c_int = 0;

/// Flatten every page of `path` in place: each widget's appearance becomes
/// ordinary page content and the field itself goes away (§6 M9).
///
/// **What flattening is for.** A filled form is still a form: the answers live
/// in fields a reader can re-open, re-type and — with the right tool — quietly
/// change, and a reader that decides not to draw a widget draws a blank form.
/// Flattened, the answers are ink on the page like any other ink. It is the
/// hardening §6 M9 offers in place of the cryptographic signing that is
/// deferred, and it is a one-way door, which is why it is a choice on the
/// Save-as card and never something a plain `s` does.
///
/// **After the fill, never before.** Flattening removes the fields, so a
/// flatten that ran first would have nothing to flatten and the answers would
/// have nowhere to go. It is therefore its own pass over the finished file —
/// the same shape, and for the same reason, as the fill's.
///
/// **The caller holds `vector::pdf::lock()`.**
#[allow(unsafe_code)]
pub fn flatten_file(path: &Path) -> Result<()> {
    let bindings = bindings()?;
    let name = path
        .to_str()
        .ok_or_else(|| DocError::Decode("pdf flatten: path is not utf-8".into()))?;
    let document = unsafe { bindings.FPDF_LoadDocument(name, None) };
    if document.is_null() {
        return Err(DocError::Decode(
            "pdf flatten: cannot open the document".into(),
        ));
    }
    let result = flatten_and_save(bindings, document, path);
    unsafe { bindings.FPDF_CloseDocument(document) };
    result
}

#[allow(unsafe_code)]
fn flatten_and_save(
    bindings: &dyn PdfiumLibraryBindings,
    document: FPDF_DOCUMENT,
    dest: &Path,
) -> Result<()> {
    // The form-fill environment has to be up: it is what builds the widgets'
    // appearance streams, and flattening is the act of moving those streams
    // into the page. Without it, a field whose appearance pdfium has not
    // regenerated yet flattens to nothing at all.
    let mut info: FPDF_FORMFILLINFO = unsafe { std::mem::zeroed() };
    info.version = 2;
    let form = unsafe { bindings.FPDFDOC_InitFormFillEnvironment(document, &mut info) };
    let count = unsafe { bindings.FPDF_GetPageCount(document) };
    for index in 0..count {
        let page = unsafe { bindings.FPDF_LoadPage(document, index) };
        if page.is_null() {
            log::warn!("pdf flatten: no page {index}");
            continue;
        }
        if !form.is_null() {
            unsafe { bindings.FORM_OnAfterLoadPage(page, form) };
        }
        // A page with no widgets on it comes back `FLATTEN_NOTHINGTODO`, which
        // is a success: it is already flat.
        if unsafe { bindings.FPDFPage_Flatten(page, FLAT_NORMALDISPLAY) } == FLATTEN_FAIL {
            log::warn!("pdf flatten: page {index} refused");
        }
        unsafe {
            if !form.is_null() {
                bindings.FORM_OnBeforeClosePage(page, form);
            }
            bindings.FPDF_ClosePage(page);
        }
    }
    let saved = save_copy(bindings, document, dest);
    if !form.is_null() {
        unsafe { bindings.FPDFDOC_ExitFormFillEnvironment(form) };
    }
    saved
}

// ── Saving ─────────────────────────────────────────────────────────────────

/// `FPDF_SaveAsCopy` writes through a callback rather than to a path, so this
/// is the callback: a C struct whose first member is pdfium's own, followed by
/// the buffer the blocks are appended to. pdfium hands the struct's address
/// back to every call, and the layout is what makes the cast on the other side
/// of it legal.
#[repr(C)]
struct Writer {
    base: FPDF_FILEWRITE,
    out: Vec<u8>,
}

#[allow(unsafe_code)]
unsafe extern "C" fn write_block(
    this: *mut FPDF_FILEWRITE,
    data: *const c_void,
    size: c_ulong,
) -> c_int {
    if this.is_null() || data.is_null() {
        return 0;
    }
    let writer = &mut *(this as *mut Writer);
    let block = std::slice::from_raw_parts(data as *const u8, size as usize);
    writer.out.extend_from_slice(block);
    1
}

/// Save the filled document to `dest`, temp-then-rename like every other writer
/// in this crate so an overwrite that fails half way leaves the original where
/// it was.
#[allow(unsafe_code)]
fn save_copy(
    bindings: &dyn PdfiumLibraryBindings,
    document: FPDF_DOCUMENT,
    dest: &Path,
) -> Result<()> {
    let mut writer = Writer {
        base: FPDF_FILEWRITE {
            version: 1,
            WriteBlock: Some(write_block),
        },
        out: Vec::new(),
    };
    let ok = bindings.is_true(unsafe {
        bindings.FPDF_SaveAsCopy(
            document,
            &mut writer as *mut Writer as *mut FPDF_FILEWRITE,
            0,
        )
    });
    if !ok {
        return Err(DocError::Decode("pdf form: save failed".into()));
    }
    let tmp = crate::save::temp_sibling(dest);
    if let Err(e) = std::fs::write(&tmp, &writer.out) {
        // A write that ran out of room leaves the part of it that fit.
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// The process's pdfium bindings, as the raw trait.
///
/// `PdfiumLibraryBindingsAccessor` is pdfium-render's own public door to the
/// singleton every one of its wrappers reaches through; the instance has to
/// exist first, which is what the [`crate::vector::pdf::pdfium`] call is for.
struct Library;

impl<'a> PdfiumLibraryBindingsAccessor<'a> for Library {}

fn bindings() -> Result<&'static dyn PdfiumLibraryBindings> {
    crate::vector::pdf::pdfium()?;
    Ok(Library.bindings())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit::{Annot, AnnotOp, EditDoc, Point, Style};
    use crate::vector::VectorDoc;
    use std::path::PathBuf;

    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join(name)
    }

    /// Everything a fill has to prove, in **one** test — the discipline
    /// `vector.rs` and `pdfsave.rs` both keep, for the reason they give: pdfium
    /// is one library, and a suite that walks into it from several threads at
    /// once is a suite that segfaults for reasons that have nothing to do with
    /// what it is testing.
    ///
    /// It goes the whole way round: read the questions off a real form, answer
    /// one of every kind, save through the **same path the app saves through**
    /// — annotations and all, so the two passes are proved to compose — and
    /// then read the answers back out of the file that was written.
    #[test]
    fn a_filled_form_keeps_its_answers_through_a_save() {
        let dir = match tempfile::tempdir() {
            Ok(d) => d,
            Err(e) => {
                eprintln!("skipping: {e}");
                return;
            }
        };
        let source = fixture("q-form.pdf");
        let dest = dir.path().join("q-form-v1.pdf");

        let before = match fields_of(&source) {
            Ok(f) => f,
            Err(e) => {
                // A machine without libpdfium cannot run this; it must not be
                // a machine that fails the suite (§6 M3).
                eprintln!("skipping: {e}");
                return;
            }
        };

        // ── The questions, as the file asks them ────────────────────────────
        assert_eq!(before.len(), 8, "{before:#?}");
        let names: Vec<&str> = before.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            ["name", "notes", "agree", "plan", "plan", "colour", "topics", "size"]
        );
        let kinds: Vec<FieldKind> = before.iter().map(|f| f.kind).collect();
        assert_eq!(
            kinds,
            [
                FieldKind::Text,
                FieldKind::Text,
                FieldKind::Checkbox,
                FieldKind::Radio,
                FieldKind::Radio,
                FieldKind::Combo,
                FieldKind::List,
                FieldKind::List
            ]
        );
        assert!(!before[0].multiline && before[1].multiline, "{before:#?}");
        assert_eq!(before[5].options, ["Red", "Green", "Blue"]);
        // A list box's options are read the same way a combo's are, and the
        // author's multi-select flag is the one thing that tells the two lists
        // apart. Neither has been answered, so neither has a row on.
        assert_eq!(before[6].options, ["Alpha", "Beta", "Gamma"]);
        assert_eq!(before[7].options, ["Small", "Large"]);
        assert!(
            before[6].multiselect && !before[7].multiselect,
            "{before:#?}"
        );
        assert!(
            before.iter().all(|f| f.selected.is_empty()),
            "a blank form came back with a row already chosen: {before:#?}"
        );
        assert!(
            before.iter().all(|f| !f.checked),
            "a blank form came back with something already answered: {before:#?}"
        );
        assert!(before.iter().all(|f| f.is_fillable()), "{before:#?}");
        // **The flip, through a real file.** `name` is at y 698..724 measured
        // up from the bottom of an 842 pt page, which is 118..144 measured down
        // from its top — the space the viewer draws in and the space the editor
        // opens in.
        let r = before[0].rect;
        assert!(
            (r.x0 - 180.0).abs() < 0.5 && (r.x1 - 500.0).abs() < 0.5,
            "{r:?}"
        );
        assert!(
            (r.y0 - 118.0).abs() < 0.5 && (r.y1 - 144.0).abs() < 0.5,
            "{r:?}"
        );
        // The two buttons of one group share a name and are told apart by
        // where they are — which is why a fill names an index and not a name.
        assert_ne!(before[3].rect.x0, before[4].rect.x0);

        // ── The answers, through the app's own save path ────────────────────
        let doc = EditDoc {
            fills: vec![
                Fill {
                    page: 0,
                    index: 0,
                    value: FillValue::Text("Brian Schwabauer".into()),
                },
                Fill {
                    page: 0,
                    index: 1,
                    value: FillValue::Text("line one\nline two".into()),
                },
                Fill {
                    page: 0,
                    index: 2,
                    value: FillValue::Toggle(true),
                },
                Fill {
                    page: 0,
                    index: 4,
                    value: FillValue::Toggle(true),
                },
                Fill {
                    page: 0,
                    index: 5,
                    value: FillValue::Choice(1),
                },
                // Two rows of the multi-select list, and one of the list that
                // only holds one — the set and the single answer through the
                // same pass.
                Fill {
                    page: 0,
                    index: 6,
                    value: FillValue::Choices(vec![0, 2]),
                },
                Fill {
                    page: 0,
                    index: 7,
                    value: FillValue::Choice(1),
                },
            ],
            // An annotation as well, on the same page: the fill and the mark
            // are two passes over one file (`pdfsave::save`) and this is what
            // says they compose rather than overwrite each other.
            annots: vec![Annot::paged(
                AnnotOp::Arrow {
                    from: Point::new(400.0, 600.0),
                    to: Point::new(500.0, 700.0),
                    style: Style {
                        color: crate::edit::PALETTE[0].1,
                        width: 3.0,
                    },
                },
                0,
            )],
            ..Default::default()
        };
        let bytes = crate::pdfsave::save(&source, &dest, &doc).expect("save the filled form");
        assert!(bytes > 0 && dest.exists(), "nothing was written");
        assert!(
            !dir.path().join(".q-form-v1.filled.dlv-tmp").exists(),
            "the staged intermediate was left behind"
        );

        // ── The answers, read back out of the file ──────────────────────────
        let after = fields_of(&dest).expect("reopen the saved form");
        assert_eq!(after.len(), 8, "a save must not lose a field");
        assert_eq!(after[0].value, "Brian Schwabauer");
        assert_eq!(after[1].value, "line one\nline two", "the newline was lost");
        assert!(after[2].checked, "the checkbox did not stay ticked");
        // The group answered exactly once, and on the button that was pressed.
        assert!(!after[3].checked && after[4].checked, "{after:#?}");
        assert_eq!(after[5].value, "Green");
        // The set landed whole and in the author's order, and the row that was
        // between the two chosen ones is still off. `value` is the first of
        // them, which is all a single value can say about a set.
        assert_eq!(after[6].selected, [0, 2], "{after:#?}");
        assert_eq!(after[6].value, "Alpha");
        // A single-select list holds exactly the one row it was given.
        assert_eq!(after[7].selected, [1], "{after:#?}");
        assert_eq!(after[7].value, "Large");

        // …and the answers are really **drawn**, which is the whole point of
        // the route this takes (see the module docs). pdfium's own text
        // extraction reads a page's content stream and not its widgets'
        // appearance streams, so the question is asked of the *picture*: every
        // box that was answered has ink in it and every box that was not is
        // still empty.
        let page = render_page(&dest).expect("render the saved form");
        let blank = render_page(&source).expect("render the blank form");
        for f in &after {
            let inked = ink_in(&page, f.rect);
            let was = ink_in(&blank, f.rect);
            match f.index {
                // `plan`'s first button is the one nobody pressed.
                3 => assert!(
                    inked <= was,
                    "the unanswered radio button was drawn: {was} -> {inked}"
                ),
                _ => assert!(
                    inked > was,
                    "field {} ({}) came out blank: {was} -> {inked}",
                    f.index,
                    f.name
                ),
            }
        }

        // A second renderer, which is the only witness that really counts: a
        // file that only pdfium can read is a file that was written wrong.
        // Skipped loudly on a machine without poppler.
        match std::process::Command::new("pdftotext")
            .arg("-layout")
            .arg(&dest)
            .arg("-")
            .output()
        {
            Ok(out) => {
                let text = String::from_utf8_lossy(&out.stdout).to_string();
                assert!(
                    out.stderr.is_empty(),
                    "poppler complained about the saved form: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                for wanted in ["Brian Schwabauer", "line one", "line two", "Green"] {
                    assert!(text.contains(wanted), "{wanted:?} is not in {text:?}");
                }
            }
            Err(e) => eprintln!("skipping the poppler check: {e}"),
        }

        // The arrow landed too, and nothing about the fill removed it.
        let objects = crate::pdfsave::tests::page_object_counts(&dest).expect("count objects");
        let plain = crate::pdfsave::tests::page_object_counts(&source).expect("count objects");
        assert!(
            objects[0].0 > plain[0].0,
            "the annotation did not survive the fill pass: {plain:?} -> {objects:?}"
        );

        // ── Flattened, which is the hardening §6 M9 offers ──────────────────
        //
        // The same answers, written through the same path with the third pass
        // switched on: the fields are **gone** and the words are still on the
        // paper. A flattened form is a document rather than a questionnaire.
        let flat = dir.path().join("q-form-flat.pdf");
        crate::pdfsave::save_with(
            &source,
            &flat,
            &doc,
            crate::pdfsave::Options { flatten: true },
        )
        .expect("save the flattened form");
        let flattened = fields_of(&flat).expect("reopen the flattened form");
        assert!(
            flattened.is_empty(),
            "flattening left {} widget(s) behind: {flattened:#?}",
            flattened.len()
        );
        // The appearances became page content, so the page grew objects rather
        // than losing them.
        let flat_objects = crate::pdfsave::tests::page_object_counts(&flat).expect("count");
        assert!(
            flat_objects[0].0 > plain[0].0,
            "a flattened page has less on it than a blank one: {plain:?} -> {flat_objects:?}"
        );
        // A list box's answer is a *highlight* rather than a word, so text
        // extraction cannot see it and the picture is the only witness: the
        // chosen rows are darker on the flattened page than on the blank one,
        // which is the selection having become ordinary ink.
        let flat_page = render_page(&flat).expect("render the flattened form");
        assert!(
            ink_in(&flat_page, after[6].rect) > ink_in(&blank, before[6].rect),
            "flattening lost the list box's selection"
        );
        match std::process::Command::new("pdftotext")
            .arg("-layout")
            .arg(&flat)
            .arg("-")
            .output()
        {
            Ok(out) => {
                let text = String::from_utf8_lossy(&out.stdout).to_string();
                for wanted in ["Brian Schwabauer", "Green"] {
                    assert!(
                        text.contains(wanted),
                        "flattening lost {wanted:?}: {text:?}"
                    );
                }
            }
            Err(e) => eprintln!("skipping the poppler flatten check: {e}"),
        }
        // …and a document with no form at all flattens to itself rather than
        // failing: *nothing to do* is a success.
        let nothing = dir.path().join("plain-flat.pdf");
        crate::pdfsave::save_with(
            &fixture("n-doc-3p.pdf"),
            &nothing,
            &EditDoc::default(),
            crate::pdfsave::Options { flatten: true },
        )
        .expect("flatten a document with no form");
        assert_eq!(
            crate::pdfsave::tests::page_object_counts(&nothing)
                .expect("count")
                .len(),
            3
        );

        // And a document that asks nothing has no questions — which is not an
        // error, it is most documents.
        assert!(
            fields_of(&fixture("n-doc-3p.pdf"))
                .expect("read a plain pdf")
                .is_empty(),
            "a document with no AcroForm reported fields"
        );
    }

    fn fields_of(path: &Path) -> Result<Vec<Field>> {
        let pdfium = crate::vector::pdf::pdfium()?;
        let _guard = crate::vector::pdf::lock();
        let document = pdfium
            .load_pdf_from_file(path, None)
            .map_err(|e| DocError::Decode(format!("pdf: {e}")))?;
        Ok(read(&document))
    }

    /// Page 1, rasterized at one pixel per point through the *viewer's own*
    /// back end — so what this looks at is what the app would put on screen.
    fn render_page(path: &Path) -> Result<crate::vector::PageImage> {
        let doc = crate::vector::pdf::PdfDoc::open(path, None)?;
        let (w, h) = doc.page_size(0).unwrap_or((595.0, 842.0));
        doc.render(0, w.round() as u32, h.round() as u32)
    }

    /// How many dark pixels a rectangle of the page holds. The rectangle is in
    /// page points, y-down — the same space the fields came back in — and the
    /// raster is one pixel per point, so the two are the same numbers.
    fn ink_in(page: &crate::vector::PageImage, rect: Rect) -> usize {
        let (x, y, w, h) = rect.to_pixels(page.width, page.height);
        let mut count = 0;
        for row in y..(y + h).min(page.height) {
            for col in x..(x + w).min(page.width) {
                let i = ((row * page.width + col) as usize) * 4;
                if page.rgba[i] < 128 && page.rgba[i + 1] < 128 && page.rgba[i + 2] < 128 {
                    count += 1;
                }
            }
        }
        count
    }
}
