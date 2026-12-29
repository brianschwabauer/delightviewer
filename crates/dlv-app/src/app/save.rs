//! Save and export: where a save goes, the Save-as card, and the `App`
//! methods that build each kind of save, hand it to the saver and settle it
//! when it lands.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use dlv_doc::{DocKind, Orientation};

use crate::command::Command;
use crate::export::Saver;
use crate::fileops;
use crate::state::Frame;
use crate::ui;

use super::leaving::{after_save, AfterSave};
use super::{export_names, is_export_format, App};

/// What `s` writes a model's view at, as a multiple of the window (§6 M11).
/// A picture of a 3D view at window resolution is the one size nobody wants —
/// it is what the screen already showed.
const MODEL_SAVE_SCALE: u32 = 2;

/// A save on its way to disk: which save it is (`Saver::submit`'s number),
/// the session it was made from, and for an overwrite the file it replaces.
/// One per submitted save, removed however the save ends.
///
/// `settle_save` compares the session on screen against the document when
/// the save lands: only the session the save was made from is cleaned, and
/// only if nothing has been done to it since.
pub(super) struct PendingSave {
    seq: u64,
    /// The session's file and its document as they stood when the save was
    /// asked for. `None` when there was no session.
    session: Option<(PathBuf, dlv_doc::edit::EditDoc)>,
    /// The save stands for the whole session, so landing it cleans the
    /// session. A frame or a page exported out of one does not.
    cleans: bool,
    /// The file an overwrite replaces, and the store entry its old bytes had.
    overwrite: Option<(PathBuf, Option<dlv_doc::store::Fingerprint>)>,
    /// That fingerprint was taken from the file, by a session with no link
    /// to the store: the save did not put the entry on, so on landing the
    /// entry moves to the new bytes rather than going.
    carry: bool,
    /// `s o`: show the file in the file manager once it has landed.
    reveal: bool,
}

#[cfg(test)]
impl PendingSave {
    /// A running save over `path` with no session, as `submit_save` would
    /// record it.
    pub(super) fn over(seq: u64, path: &Path) -> PendingSave {
        PendingSave {
            seq,
            session: None,
            cleans: false,
            overwrite: Some((path.to_path_buf(), None)),
            carry: false,
            reveal: false,
        }
    }

    /// A running save of the whole session `doc` on `path`, as
    /// `submit_save` would record it: over `path` itself, with the entry its
    /// old bytes had, when `overwrite` says so.
    pub(super) fn of_session(
        seq: u64,
        path: &Path,
        doc: dlv_doc::edit::EditDoc,
        overwrite: Option<Option<dlv_doc::store::Fingerprint>>,
    ) -> PendingSave {
        PendingSave {
            seq,
            session: Some((path.to_path_buf(), doc)),
            cleans: true,
            overwrite: overwrite.map(|fp| (path.to_path_buf(), fp)),
            carry: false,
            reveal: false,
        }
    }
}

impl PendingSave {
    /// The session document this save was made from, when it was made from
    /// the session on `path`.
    fn doc_for(&self, path: &Path) -> Option<&dlv_doc::edit::EditDoc> {
        self.session
            .as_ref()
            .filter(|(p, _)| p == path)
            .map(|(_, doc)| doc)
    }
}

/// What a save that has landed means for the session on screen
/// (`session_after_save`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settled {
    /// The session is the one the save was made from, untouched since: it
    /// is saved. After an overwrite its edits are in the file now, and it
    /// starts again from nothing.
    Saved,
    /// The session is on the saved file but has moved since the save was
    /// asked for: it stays unsaved. After an overwrite what it holds now
    /// goes on top of the file as written — the part that was baked cannot
    /// be taken back out of an edit in general.
    LaterEdits,
    /// The session is some other file's, or there is none, or the save did
    /// not stand for it: not this save's business.
    Untouched,
}

/// [`Settled`] for a session (`path`, `doc`) when a save lands that was made
/// from `submitted` (`None` when it does not stand for a session).
/// `overwrote` is the file an overwrite replaced: a session on that file is
/// the save's business even when the save was not made from it.
fn session_after_save(
    session: Option<(&Path, &dlv_doc::edit::EditDoc)>,
    submitted: Option<(&Path, &dlv_doc::edit::EditDoc)>,
    overwrote: Option<&Path>,
) -> Settled {
    let Some((path, doc)) = session else {
        return Settled::Untouched;
    };
    let Some(target) = overwrote.or(submitted.map(|(from, _)| from)) else {
        return Settled::Untouched;
    };
    if path != target {
        Settled::Untouched
    } else if submitted == Some((path, doc)) {
        Settled::Saved
    } else {
        Settled::LaterEdits
    }
}

/// Which of the three save paths a document takes.
///
/// This is an **exhaustive match on [`DocKind`]**, on purpose, and it is the
/// fix for a bug worth remembering. `save_edits` used to decide by asking a
/// sequence of questions — "is it a still? no? then it is a clip" — and an
/// animated still answers *no* to "is it a still?" while wanting neither the
/// still bake nor the clip's frame walk. When M6 added it, the clip branch
/// swallowed it and `s` silently wrote nothing ("Nothing to save"), because
/// `edit_clip()` finds no `Doc::Temporal` behind a gif. Reordering the `if`s
/// fixed the symptom and left the shape that caused it: a fourth kind would
/// have fallen through the same crack.
///
/// So the routing is a value with no `_` arm. Adding a `DocKind` now fails to
/// compile until someone says which save it gets, and `routes_by_kind` pins
/// every existing answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SaveRoute {
    /// One CPU bake, one encode (`dlv_doc::save`).
    Still,
    /// The same bake once per frame, re-encoded animated (`dlv_doc::animsave`).
    Animated,
    /// A decode/render/encode walk or a stream copy (`videoexport`).
    Clip,
    /// The marks written into the pages' own content and the whole document
    /// saved as a copy (`dlv_doc::pdfsave`).
    Document,
    /// The view rendered offscreen at export resolution, read back, and fed
    /// through the still bake (§6 M11). The one save in the app that is not
    /// baked from source pixels, because a mesh has no source pixels.
    Model,
    /// The marks spliced into the drawing's own text as one group, and the
    /// crop written as its viewBox (§6 M12, `dlv_doc::svgsave`). The only save
    /// in the app that writes **source**.
    Drawing,
}

impl SaveRoute {
    /// `None` when edit mode is not open on anything saveable — which, since
    /// §6 M12 gave the drawing its own save, is nothing at all. The `Option`
    /// stays because the *kind* is optional: there may be no session.
    pub(super) fn of(kind: Option<DocKind>) -> Option<SaveRoute> {
        match kind? {
            DocKind::Still => Some(SaveRoute::Still),
            DocKind::AnimatedStill => Some(SaveRoute::Animated),
            DocKind::Video | DocKind::Audio => Some(SaveRoute::Clip),
            DocKind::Pdf => Some(SaveRoute::Document),
            DocKind::Model => Some(SaveRoute::Model),
            DocKind::Svg => Some(SaveRoute::Drawing),
            // §6 M13: a specimen sheet is a picture of a file, not the file,
            // and a font is view-only. There is nothing here to save.
            DocKind::Font => None,
        }
    }
}

/// Where a save is going, decided by the key that asked for it rather than by
/// the function that writes the file.
///
/// `s` never overwrites and never asks; `Ctrl`+`s` always overwrites and never
/// asks; Save-as hands over a name someone typed. Every save path takes one of
/// these instead of a `bool`, because "overwrite: false" stopped being enough
/// to say where a file goes the moment a third answer existed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Dest {
    /// The next free `-vN` beside the source, reserved so two saves in flight
    /// cannot collide.
    Versioned,
    /// The source itself.
    Overwrite,
    /// A path Save-as was given.
    Exact(PathBuf),
}

/// Turn a [`Dest`] into the path a job writes and whether it is replacing
/// something — the one place that decision is made, so `s`, `Ctrl`+`s` and
/// Save-as cannot disagree about what "overwrite" means.
///
/// A versioned save *reserves* its name, so a second `s` pressed before the
/// first finishes encoding lands on `-v2` rather than fighting for `-v1`.
fn resolve(
    saver: &mut Saver,
    source: &Path,
    dest: Dest,
    ext: &str,
    screenshot: Option<&(PathBuf, PathBuf)>,
) -> (PathBuf, bool) {
    // A stdin screenshot's *default* saves — `s`, `Ctrl`+`s`, the `s` chords —
    // land in the screenshots folder under the kept file's own timestamped
    // name, not beside a file the cache drops after a day. A Save-as that
    // typed a path (`Dest::Exact`) said where it wants to go and is left
    // alone. The extension follows the save (`s j` writes a `.jpg`).
    let dest = match (screenshot, dest) {
        (Some((tmp, to)), Dest::Versioned | Dest::Overwrite) if source == tmp => {
            if let Some(dir) = to.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            Dest::Exact(to.with_extension(ext))
        }
        (_, dest) => dest,
    };
    // **A camera RAW is never written over, and nothing is ever written
    // under a RAW's name.** Nothing here can write one, so an "overwrite" of
    // it would put a JPEG's bytes under the `.CR2` name and the sensor data
    // would be gone — and a typed `IMG_2.CR2` from a JPEG would do the same
    // to the RAW beside it, or leave a JPEG every RAW reader chokes on.
    // `Ctrl`+`s` on one is therefore `s`: the new versioned file beside it.
    // Save-as refuses any RAW name before it gets here
    // (`App::save_as_targets_raw`); this is the backstop.
    let dest = match dest {
        Dest::Overwrite if dlv_doc::raw::is_raw_extension(source) => Dest::Versioned,
        Dest::Exact(path) if dlv_doc::raw::is_raw_extension(&path) => Dest::Versioned,
        dest => dest,
    };
    match dest {
        Dest::Versioned => (saver.reserve_ext(source, ext), false),
        Dest::Overwrite => (source.to_path_buf(), true),
        // A typed name that happens to *be* the source's is an overwrite, and
        // the toast has to say "Overwrote" rather than "Saved" — the file the
        // viewer is looking at is the file that changed.
        Dest::Exact(path) => {
            let overwrite = path == source;
            (path, overwrite)
        }
    }
}

/// One frame's worth of the Save-as dialog's keyboard, read in a single
/// `ctx.input` borrow so the router can hold `&mut self` while it acts on
/// them.
struct SaveAsKeys {
    down: bool,
    up: bool,
    left: bool,
    right: bool,
    space: bool,
    enter: bool,
    esc: bool,
    rename: bool,
    rename_fresh: bool,
    reset: bool,
}

/// Save-as's answer to a name with a RAW's extension.
const RAW_OVERWRITE_REFUSAL: &str = "a camera RAW cannot be written — pick another name";

impl App {
    // ── Saving (§4.5, §6 M4) ───────────────────────────────────────────────

    /// The Save-as dialog's share of the pointer. Always returns true: it is
    /// modal, so nothing behind it may also act on the press.
    ///
    /// A press **is** the action for a segment or a tab — picking one out of a
    /// row of alternatives is a single decision, and making you press and then
    /// confirm is one step too many. The button and the `×` wait for the
    /// release over themselves, the way buttons do, so a press you slide off
    /// is a press you took back. The slider keeps the pointer for the whole
    /// drag.
    pub(super) fn save_as_pointer(
        &mut self,
        area: egui::Rect,
        pointer: &crate::edit::Pointer,
        now: Instant,
    ) -> bool {
        use ui::saveas::Target;

        let Some(pos) = pointer.pos else { return true };
        let Some(dialog) = &self.saveas else {
            return true;
        };
        let target = ui::saveas::hit(area, dialog, pos, now);
        let covers = ui::saveas::covers(area, dialog, pos, now);
        let (sliding, sliding_dpi, sliding_duration) =
            (dialog.sliding, dialog.sliding_dpi, dialog.sliding_duration);

        // A live slider drag owns the pointer wherever it has wandered to, so
        // running off the end of the track does not drop the knob.
        if sliding || sliding_dpi || sliding_duration {
            let layout = ui::saveas::layout(area, dialog, now);
            let track = if sliding {
                layout.quality
            } else if sliding_dpi {
                layout.resolution
            } else {
                layout.duration
            };
            if let Some(track) = track {
                let t = ui::saveas::track_t(track, pos.x);
                if let Some(d) = &mut self.saveas {
                    if sliding {
                        d.set_knob(t);
                        d.sliding = pointer.down;
                    } else if sliding_dpi {
                        d.set_dpi_t(t);
                        d.sliding_dpi = pointer.down;
                    } else {
                        d.set_duration_t(t);
                        d.sliding_duration = pointer.down;
                    }
                }
            }
            self.cursor = Some(egui::CursorIcon::Grabbing);
            self.bar_hot = Some(ui::editbar::Hit::ExportRow(ui::saveas::hover_id(
                if sliding {
                    Target::Quality(0.0)
                } else if sliding_dpi {
                    Target::Resolution(0.0)
                } else {
                    Target::Duration(0.0)
                },
            )));
            return true;
        }

        self.bar_hot = target.map(|t| ui::editbar::Hit::ExportRow(ui::saveas::hover_id(t)));
        if covers {
            self.cursor = Some(match target {
                Some(Target::Name) => egui::CursorIcon::Text,
                Some(Target::Quality(_) | Target::Resolution(_) | Target::Duration(_)) => {
                    egui::CursorIcon::Grab
                }
                Some(_) => egui::CursorIcon::PointingHand,
                None => egui::CursorIcon::Default,
            });
        }

        if pointer.pressed {
            // Whatever was pressed, the arrows move there too — otherwise the
            // hand and the keyboard end up disagreeing about where you are.
            if let Some(stop) = target.and_then(Target::stop) {
                if let Some(d) = &mut self.saveas {
                    d.focus = stop;
                }
            }
            // Everything on the card wears the toolbar's press — the squeeze
            // under the finger — even the controls that act on the press
            // rather than waiting for the release. Feeling a button go down is
            // not the same thing as it waiting to see whether you meant it.
            if let Some(t) = target.filter(|t| !matches!(t, Target::Name)) {
                self.bar_press = Some((
                    ui::editbar::Hit::ExportRow(ui::saveas::hover_id(t)),
                    now,
                    false,
                ));
            }
            match target {
                Some(Target::Tab(tab)) => {
                    if let Some(d) = &mut self.saveas {
                        d.set_tab(tab);
                    }
                }
                Some(Target::Format(i)) => {
                    if let Some(d) = &mut self.saveas {
                        d.set_row(i);
                    }
                }
                Some(Target::Audio(mute)) => {
                    if let Some(d) = &mut self.saveas {
                        d.mute = mute;
                    }
                }
                Some(Target::Quality(t)) => {
                    if let Some(d) = &mut self.saveas {
                        d.set_knob(t);
                        d.sliding = true;
                    }
                }
                Some(Target::Resolution(t)) => {
                    if let Some(d) = &mut self.saveas {
                        d.set_dpi_t(t);
                        d.sliding_dpi = true;
                    }
                }
                Some(Target::Duration(t)) => {
                    if let Some(d) = &mut self.saveas {
                        d.set_duration_t(t);
                        d.sliding_duration = true;
                    }
                }
                Some(Target::Motion(print)) => {
                    if let Some(d) = &mut self.saveas {
                        d.motion = match print {
                            true => crate::turntable::Motion::Print,
                            false => crate::turntable::Motion::Turntable,
                        };
                    }
                }
                Some(Target::Pages(all)) => {
                    if let Some(d) = &mut self.saveas {
                        d.pages_all = all;
                    }
                }
                Some(Target::Flatten(on)) => {
                    if let Some(d) = &mut self.saveas {
                        d.flatten = on;
                    }
                }
                // Buttons commit on release, not on press — the press above
                // is only how they look while they are held.
                Some(Target::Save | Target::Close) => {}
                // The field takes egui's own caret placement from the click,
                // which lands where the pointer actually is — better than any
                // position this could pick.
                Some(Target::Name) => {}
                // Clicking off a modal dismisses it — the same thing Esc does,
                // reached with the hand that is already on the mouse.
                None if !covers => self.saveas = None,
                None => {}
            }
        }

        if pointer.released {
            if let Some((pressed, _, _)) = self.bar_press.take() {
                let same =
                    target.map(|t| ui::editbar::Hit::ExportRow(ui::saveas::hover_id(t)) == pressed);
                if same == Some(true) {
                    match target {
                        Some(Target::Save) => self.commit_save_as(),
                        Some(Target::Close) => self.saveas = None,
                        _ => {}
                    }
                }
            }
        }
        true
    }

    /// `S` — and `Alt`+`S`, which is the same dialog opened on the image tab.
    ///
    /// It opens on whatever `s` would have done, so the easy path and the
    /// advanced one never disagree about the default: the source's own format,
    /// the versioned name, nothing muted.
    pub(super) fn open_save_as(&mut self, image_tab: bool) {
        let Some(mut d) = self.new_save_as() else {
            return;
        };
        // Blocked on the row the source would have opened on: step off it, or
        // the dialog opens on something Enter cannot do.
        if !d.row_enabled(d.row()) {
            d.step_focus(1);
        }
        if image_tab {
            d = d.on_image_tab();
        }
        let name = self.save_as_name(d.ext(), d.page_span());
        d.suggest_name(&name);
        // Open on the name, caret before the extension. It is the field most
        // people came here to change, and the one that cannot be reached
        // without either arrowing down to it or knowing about `r`.
        d.focus_name();
        // Opened at its final size: a card that assembles itself every time
        // you press `S` is a card you wait for. Only *changes* animate.
        d.settle_anim();
        self.saveas = Some(d);
    }

    /// **The card this document would be saved through**, built and not shown.
    ///
    /// Shown, it is Save-as. Unshown, it is the answer to "what can this file
    /// become": the `s` chords ask it which formats exist (`SaveAs::select`)
    /// and then read the job description straight off it, so a chord and the
    /// dialog cannot disagree about what `avif` means for an animation.
    fn new_save_as(&self) -> Option<ui::saveas::SaveAs> {
        use ui::saveas::{Media, SaveAs};

        let path = self.path();
        // The **file on screen**, session or no session. Save-as is always
        // opened on one (`ensure_save_session` runs first), but the chords ask
        // this question to draw their card and to find out whether a format
        // applies at all — and "what can this file become" is a question about
        // the file, not about whether anybody has edited it yet.
        let kind = self.edit_kind().or_else(|| self.view_kind())?;
        SaveRoute::of(Some(kind))?;
        let has_audio = self.edit_clip().is_some_and(|(info, _)| info.has_audio);
        let mut d = match kind {
            DocKind::Video => SaveAs::clip(
                Media::Video,
                crate::videoexport::Container::same_as(&path),
                has_audio,
            ),
            DocKind::Audio => SaveAs::clip(
                Media::Audio,
                crate::videoexport::Container::Audio(crate::videoexport::AudioOnly::same_as(&path)),
                has_audio,
            ),
            DocKind::AnimatedStill => SaveAs::animation(dlv_doc::AnimFormat::same_as(&path)),
            // A PDF saves as a PDF, and the card is a name and a Save (§6 M7).
            DocKind::Pdf => SaveAs::document(
                self.vector.as_ref().map(|v| v.page_count()).unwrap_or(1),
                self.vector.as_ref().map(|v| v.page).unwrap_or(0),
                self.vector.as_ref().is_some_and(|v| v.info.has_form()),
            ),
            // A model saves a picture of the view and nothing else (§6 M11),
            // so the card is the image rows: format, the scale ladder, quality,
            // a name.
            // The motion row is a toolpath's: only a G-code file has a print
            // order to draw itself in (2026-08-08).
            DocKind::Model => SaveAs::model(
                self.model
                    .as_ref()
                    .is_some_and(|v| matches!(v.scene.as_ref(), dlv_doc::model::Scene::Path(_))),
            ),
            // A drawing saves as a drawing, and as a picture of one (§6 M12).
            DocKind::Svg => SaveAs::drawing(),
            _ => SaveAs::still(dlv_doc::save::Format::same_as(&path)),
        };
        // The stream-copy note is a **clip's**: it explains why "trim only"
        // cannot be used, and "trim only" is a row only a clip's format picker
        // has. Anything else was printing a warning about a choice that was
        // not on the card.
        d.copy_block = matches!(kind, DocKind::Video | DocKind::Audio)
            .then(|| self.copy_block())
            .flatten();
        Some(d)
    }

    /// The name the Save-as card should be showing, for the save it currently
    /// describes.
    ///
    /// A **set** of pages shows its first member — `doc-p1-v1.png` — rather
    /// than the single file's name: the field has to say what is about to be
    /// written, and `-pNN` is most of what is surprising about it. The rest of
    /// the set follows from the stem, which is what `save_pages` takes back out
    /// of whatever is typed there.
    fn save_as_name(&self, ext: &str, pages: usize) -> String {
        if pages <= 1 {
            return self.versioned_name(ext);
        }
        let path = self.path();
        match &self.saver {
            Some(saver) => saver.peek_page_set(&path, ext, pages),
            None => {
                let dir = path.parent().unwrap_or_else(|| Path::new("."));
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("untitled");
                dlv_doc::naming::next_versioned_set(dir, stem, ext, pages, &[])
            }
        }
        .first()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
    }

    /// The file name `s` would write for the current file with extension
    /// `ext` — reservations included, so a dialog opened while an avif is
    /// still encoding shows `-v2` rather than the `-v1` it is about to take.
    fn versioned_name(&self, ext: &str) -> String {
        let path = self.path();
        match &self.saver {
            Some(saver) => saver.peek_ext(&path, ext),
            None => dlv_doc::naming::next_versioned_for(&path, ext, &[]),
        }
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
    }

    /// `0` in the dialog: every setting back to what it opened with, name
    /// included.
    pub(super) fn save_as_reset(&mut self) {
        if let Some(d) = &mut self.saveas {
            d.reset();
        }
        let Some(d) = &self.saveas else { return };
        let suggestion = self.save_as_name(d.ext(), d.page_span());
        if let Some(d) = &mut self.saveas {
            d.suggest_name(&suggestion);
        }
    }

    /// `r` in the dialog: the suggested name back, and the caret in it. The
    /// versioned name is the app's to compute, which is why this is not
    /// `SaveAs`'s own — and putting it *back* is what makes `R` (clear) and
    /// `r` (restore) a round trip rather than a one-way door.
    pub(super) fn save_as_reset_name(&mut self) {
        let Some(d) = &self.saveas else { return };
        let suggestion = self.save_as_name(d.ext(), d.page_span());
        if let Some(d) = &mut self.saveas {
            d.reset_name(&suggestion);
        }
    }

    /// Keep the dialog's name and the copy row's availability honest while it
    /// is up: the format may have changed since the last frame, and so may the
    /// document (a background decode can tell us the clip has sound).
    fn tick_save_as(&mut self) {
        let Some(d) = &self.saveas else { return };
        let want = d.ext();
        let span = d.page_span();
        let suggestion = self.save_as_name(want, span);
        // Only a clip's picker has the row this note is about (`open_save_as`).
        let block = matches!(self.edit_kind(), Some(DocKind::Video | DocKind::Audio))
            .then(|| self.copy_block())
            .flatten();
        let dir = self.path().parent().map(|p| p.to_path_buf());
        let Some(d) = &mut self.saveas else { return };
        d.copy_block = block;
        // A block that lands while the dialog is up must not leave the
        // selection sitting on a format Save can no longer write.
        if !d.row_enabled(d.row()) {
            // `step_format`, not `step_value`: the focus may be anywhere, and
            // `step_value` would move whatever row it is on instead.
            d.step_format(1);
        }
        if d.format_moved() {
            d.suggest_name(&suggestion);
        }
        // Only the app knows the directory, so only the app can say whether
        // the file the dialog is about to write is already there.
        d.exists = match (&dir, d.checked_name()) {
            (Some(dir), Ok(name)) => dir.join(name).exists(),
            _ => false,
        };
        // …and whether it is named as a camera RAW, which is not a file this
        // can write at all: said while the name is typed, not after Enter,
        // and with the button saying Save rather than Overwrite.
        let name = d.checked_name().ok().map(str::to_string);
        let targets_raw = name.is_some_and(|n| self.save_as_targets_raw(&n));
        let Some(d) = &mut self.saveas else { return };
        if targets_raw {
            d.exists = false;
            d.error = Some(RAW_OVERWRITE_REFUSAL.to_string());
        }
    }

    /// Is the Save-as name `name` a camera RAW's — the RAW on screen, the
    /// one beside the JPEG on screen, or a new name with a RAW's extension?
    /// Nothing this writes is a RAW, so none of them is a name it may take
    /// (`resolve`), whatever the file on screen is.
    fn save_as_targets_raw(&self, name: &str) -> bool {
        dlv_doc::raw::is_raw_extension(Path::new(name))
    }

    /// Enter, in the Save-as dialog: run the save it describes.
    pub(super) fn commit_save_as(&mut self) {
        let Some(d) = &self.saveas else { return };
        let name = match d.checked_name() {
            Ok(name) => name.to_string(),
            Err(e) => {
                if let Some(d) = &mut self.saveas {
                    d.error = Some(e);
                }
                return;
            }
        };
        if self.save_as_targets_raw(&name) {
            if let Some(d) = &mut self.saveas {
                d.error = Some(RAW_OVERWRITE_REFUSAL.to_string());
            }
            return;
        }
        let what = d.what();
        // A stdin screenshot's Save-as writes where its defaults write — the
        // screenshots folder — not beside a file the cache drops.
        let dir = match &self.screenshot {
            Some((tmp, to)) if *tmp == self.path() => to.parent().map(Path::to_path_buf),
            _ => self.path().parent().map(Path::to_path_buf),
        };
        let dest = match dir {
            Some(dir) => {
                let _ = std::fs::create_dir_all(&dir);
                Dest::Exact(dir.join(&name))
            }
            None => Dest::Versioned,
        };
        self.saveas = None;
        self.dispatch_save(what, dest);
    }

    /// Run the save a [`ui::saveas::What`] describes. Shared by the card's
    /// Enter and by the `s` chords, which is what makes a chord's export and
    /// the same format picked in the dialog the same code path rather than two
    /// that agree today.
    fn dispatch_save(&mut self, what: ui::saveas::What, dest: Dest) {
        use ui::saveas::What;

        match what {
            What::Still(format) => self.save_edits(dest, Some(format)),
            What::Animation(format) => self.save_animation(dest, Some(format)),
            What::Frame(format) => match self.edit_kind() {
                Some(DocKind::Video) => self.save_video_frame(format, dest),
                _ => self.save_current_frame(format, dest),
            },
            What::Clip {
                container,
                mode,
                mute,
                crf,
                audio_q,
            } => self.save_clip(dest, container, mode, mute, crf, audio_q),
            What::Document { flatten } => self.save_document_with(dest, flatten),
            What::Pages { format, all, dpi } => self.save_pages(format, all, dpi, dest),
            What::Model { format, scale } => self.save_model_image(format, scale, dest),
            What::Turntable {
                format,
                seconds,
                motion,
            } => self.save_turntable(format, seconds, motion, dest),
            What::Drawing => self.save_drawing(dest),
            What::Raster { format, scale } => self.save_drawing_image(format, scale, dest),
        }
    }

    /// One `s` chord: the export at the format's own defaults, or — with
    /// Shift on the second letter — the Save-as card opened on that format.
    ///
    /// A format this document cannot produce does nothing at all, and does not
    /// have to be listed here to be refused: `SaveAs::select` is what knows,
    /// and it is the same answer the chord modal draws its rows from, so what
    /// is offered and what works are one fact.
    pub(super) fn export_format(&mut self, cmd: Command, settings: bool) {
        let Some(name) = self.export_name(cmd) else {
            return;
        };
        // Remembered even when the card is what came up: `s .` repeats the
        // *format*, and the settings the card was left on are the dialog's.
        self.last_export = Some(cmd);
        if settings {
            self.open_save_as(false);
            if let Some(d) = &mut self.saveas {
                d.select(name);
            }
            return;
        }
        let Some(mut d) = self.new_save_as() else {
            return;
        };
        if !d.select(name) {
            return;
        }
        // `Dest::Versioned`, which is the whole of "no questions": the name is
        // the source's with the next free `-vN` on it and the extension the
        // format brings, worked out by `resolve` inside each save.
        self.dispatch_save(d.what(), Dest::Versioned);
    }

    /// The format name a chord means **for the file on screen**, or `None`
    /// when this document cannot be written that way.
    ///
    /// `s w` is the pair that needs the list: the web's picture format and the
    /// web's video format are one request, and which of the two is meant is a
    /// question about the file. Everything else has a single answer and asks
    /// the same question anyway.
    pub(super) fn export_name(&self, cmd: Command) -> Option<&'static str> {
        export_names(cmd)
            .iter()
            .copied()
            .find(|name| self.new_save_as().is_some_and(|mut d| d.select(name)))
    }

    /// **The chords this file actually has**, for the helper modal — which is
    /// what makes it double as "what can this become?".
    pub(super) fn save_chords(&self) -> Vec<(egui::Key, Command)> {
        crate::keymap::SAVE_CHORDS
            .iter()
            .copied()
            .filter(|(_, cmd)| !is_export_format(*cmd) || self.export_name(*cmd).is_some())
            .filter(|(_, cmd)| *cmd != Command::ExportRepeat || self.last_export.is_some())
            .collect()
    }

    /// `s y` — the export, yanked instead of written.
    ///
    /// The clipboard is a **picture** destination: `wl-copy` serves one buffer
    /// of one type, and `image/png` is the one every consumer on the desktop
    /// accepts (`fileops::copy_image_png` says why). So this is the still
    /// save's own bake, encoded in memory and piped rather than written —
    /// the same pixels `s s` would have put in the file, edits included, which
    /// is the whole difference between this and `y`.
    ///
    /// A clip, a document and a model have no single picture in them, so they
    /// fall back to what `y` already answers with: the path, which is what the
    /// application on the other end of the paste would have asked for anyway.
    pub(super) fn export_clipboard(&mut self) {
        let path = self.path();
        let Some(frame) = self.library.still(&path).cloned() else {
            self.copy_image();
            return;
        };
        let edit = self
            .edit
            .as_ref()
            .map(|s| s.doc.clone())
            .unwrap_or_default();
        if self.copying {
            return;
        }
        self.copying = true;
        // The bake is the save's own and has never been allowed on the event
        // loop for a *file*; it is no more allowed on it for a clipboard.
        fileops::copy_async(
            false,
            self.library.sender(),
            self.library.waker_handle(),
            move || {
                dlv_doc::save::bake_source(
                    frame.width,
                    frame.height,
                    frame.source(),
                    frame.orientation,
                    &edit,
                )
                .map_err(|e| e.to_string())
                .and_then(|baked| {
                    dlv_doc::save::encode(&baked, dlv_doc::save::Format::Png)
                        .map_err(|e| e.to_string())
                })
            },
        );
    }

    /// `s o` — the file that was just written, shown where it lives.
    ///
    /// It runs on a thread for `pick_file`'s reason: everything in `dbus.rs`
    /// blocks, and a file manager being *started* to answer this is a second
    /// or two of somebody else's process. Nothing comes back — the toast for
    /// the save itself has already been shown, and a second one saying a
    /// window opened would be describing something the user can see.
    fn reveal_file(&self, path: PathBuf) {
        std::thread::spawn(move || {
            if let Err(e) = crate::fileops::reveal(&path) {
                log::warn!("reveal: {e}");
            }
        });
    }

    /// `s` (versioned) and `Ctrl`+`s` (overwrite in place). Which of the three
    /// save paths it is, is [`SaveRoute`]'s decision, not this function's.
    pub(super) fn save_edits(&mut self, dest: Dest, format: Option<dlv_doc::save::Format>) {
        match SaveRoute::of(self.edit_kind()) {
            None => return,
            Some(SaveRoute::Animated) => {
                self.save_animation(dest, None);
                return;
            }
            Some(SaveRoute::Clip) => {
                let container = match self.edit_kind() {
                    Some(DocKind::Audio) => crate::videoexport::Container::Audio(
                        crate::videoexport::AudioOnly::same_as(&self.path()),
                    ),
                    _ => crate::videoexport::Container::same_as(&self.path()),
                };
                let crf = container.default_crf();
                let audio_q = container.default_audio_quality();
                self.save_clip(
                    dest,
                    container,
                    crate::videoexport::Mode::Exact,
                    false,
                    crf,
                    audio_q,
                );
                return;
            }
            Some(SaveRoute::Document) => {
                self.save_document(dest);
                return;
            }
            Some(SaveRoute::Drawing) => {
                self.save_drawing(dest);
                return;
            }
            Some(SaveRoute::Model) => {
                // §6 M11's `s`: the view at **twice** the window. A screenshot
                // of a 3D view at window resolution is the one size nobody
                // wants — it is what the screen already showed.
                self.save_model_image(
                    format.unwrap_or(dlv_doc::save::Format::Png),
                    MODEL_SAVE_SCALE,
                    dest,
                );
                return;
            }
            Some(SaveRoute::Still) => {}
        }
        let Some(state) = &self.edit else { return };
        let path = state.path.clone();
        let edit = state.doc.clone();
        let Some(frame) = self.library.still(&path).cloned() else {
            self.toasts.notify("Nothing to save".to_string(), true);
            return;
        };
        let format = format.unwrap_or_else(|| dlv_doc::save::Format::same_as(&path));
        self.ensure_saver();
        let Some(saver) = &mut self.saver else { return };
        let (dest, overwrite) = resolve(saver, &path, dest, format.ext(), self.screenshot.as_ref());
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let overwritten = overwrite.then(|| dest.clone());
        let job = crate::export::Job::Still(crate::export::StillJob {
            dest,
            format,
            frame,
            edit,
            overwrite,
            // A file save: a JPEG keeps the camera, the exposure, the time
            // and the place the source had.
            exif_from: Some(path),
        });
        // avif is seconds, not milliseconds — say something immediately, and
        // replace it when the file lands.
        self.submit_save(job, overwritten, true, format!("Saving {name}…"));
    }

    /// `s` / `Ctrl`+`s` / the dialog, for a PDF (§6 M7).
    ///
    /// The only save that hands the worker a **path** rather than pixels: a
    /// page has no decoded form the app is holding, and pdfium's document
    /// handles cannot cross a thread (`dlv_doc::vector::pdf`), so the file is
    /// re-opened on the worker and edited there. The format never varies —
    /// a PDF saves as a PDF — so unlike every other route this one takes no
    /// format at all.
    fn save_document(&mut self, dest: Dest) {
        self.save_document_with(dest, false)
    }

    /// The same, with the Save-as card's own answer about the form fields.
    fn save_document_with(&mut self, dest: Dest, flatten: bool) {
        // A PDF opened with a password is not written back out.
        if self.refuse_protected() {
            return;
        }
        let Some(state) = &self.edit else { return };
        let path = state.path.clone();
        let edit = state.doc.clone();
        self.ensure_saver();
        let Some(saver) = &mut self.saver else { return };
        let (dest, overwrite) = resolve(saver, &path, dest, "pdf", self.screenshot.as_ref());
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let overwritten = overwrite.then(|| dest.clone());
        let job = crate::export::Job::Pdf(crate::export::PdfJob {
            dest,
            src: path,
            edit,
            overwrite,
            options: dlv_doc::pdfsave::Options { flatten },
        });
        self.submit_save(job, overwritten, true, format!("Saving {name}…"));
    }

    /// `s` / `Ctrl`+`s` / the dialog, for an SVG (§6 M12).
    ///
    /// Like a PDF's, it hands the worker a **path** rather than pixels — the
    /// thing being edited is the file's own text, and the app is not holding
    /// it. Unlike a PDF's, what comes out is that same text with one group in
    /// it, which is what makes `s` on a drawing a thing you can read the diff
    /// of.
    fn save_drawing(&mut self, dest: Dest) {
        let Some(state) = &self.edit else { return };
        let path = state.path.clone();
        let edit = state.doc.clone();
        self.ensure_saver();
        let Some(saver) = &mut self.saver else { return };
        let (dest, overwrite) = resolve(saver, &path, dest, "svg", self.screenshot.as_ref());
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let overwritten = overwrite.then(|| dest.clone());
        let job = crate::export::Job::Svg(crate::export::SvgJob {
            dest,
            src: path,
            edit,
            overwrite,
        });
        self.submit_save(job, overwritten, true, format!("Saving {name}…"));
    }

    /// A drawing as a picture (§6 M12's Image tab, and `Alt`+`s`): the document
    /// rendered at `scale` times its own size with the marks baked on.
    fn save_drawing_image(&mut self, format: dlv_doc::save::Format, scale: u32, dest: Dest) {
        let path = self.path();
        let edit = self
            .edit
            .as_ref()
            .filter(|s| s.path == path)
            .map(|s| s.doc.clone())
            .unwrap_or_default();
        self.ensure_saver();
        let Some(saver) = &mut self.saver else { return };
        let (dest, _) = resolve(saver, &path, dest, format.ext(), self.screenshot.as_ref());
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let job = crate::export::Job::SvgImage(Box::new(crate::export::SvgImageJob {
            src: path,
            dest,
            format,
            scale,
            edit,
        }));
        self.submit_save(job, None, false, format!("Saving {name} at {scale}×…"));
    }

    /// A PDF's pages, as pictures (§6 M9's Image tab, and `Alt`+`s`).
    ///
    /// The rasterizing happens on the save worker, through the **same** edited
    /// document a save would write — the marks, the redactions, the fills and
    /// the crop all land first and the page is photographed afterwards, so what
    /// comes out is the page rather than the file it was made from.
    fn save_pages(&mut self, format: dlv_doc::save::Format, all: bool, dpi: u32, dest: Dest) {
        let path = self.path();
        let count = self.vector.as_ref().map(|v| v.page_count()).unwrap_or(1);
        let page = self.vector.as_ref().map(|v| v.page).unwrap_or(0);
        let edit = self
            .edit
            .as_ref()
            .filter(|s| s.path == path)
            .map(|s| s.doc.clone())
            .unwrap_or_default();
        let pages: Vec<usize> = match all {
            true => (0..count.max(1)).collect(),
            false => vec![page],
        };
        self.ensure_saver();
        let Some(saver) = &mut self.saver else { return };
        // **One page is a picture and is named like one**; every page is a
        // *set*, and a set is `stem-pNN` before the `-vN` with one version
        // across the batch (`naming::next_versioned_set`). A name typed into
        // the card names the single file directly, and lends the set its stem.
        let dests = if pages.len() > 1 {
            let base = match &dest {
                Dest::Exact(named) => named.clone(),
                _ => path.clone(),
            };
            saver.reserve_page_set(&base, format.ext(), pages.len())
        } else {
            vec![resolve(saver, &path, dest, format.ext(), self.screenshot.as_ref()).0]
        };
        let what = match dests.len() {
            1 => dests
                .first()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            n => format!("{n} pages"),
        };
        let job = crate::export::Job::PdfImages(Box::new(crate::export::PdfImagesJob {
            password: self.library.password(&path),
            src: path,
            pages,
            dests,
            format,
            dpi,
            edit,
        }));
        self.submit_save(job, None, false, format!("Saving {what} at {dpi} dpi…"));
    }

    /// `s` / `S` / the export dialog, for an animated still (§6 M6). The
    /// default is the source's own format, which is §1's promise that a save
    /// keeps the file type, the animation and the transparency.
    fn save_animation(&mut self, dest: Dest, format: Option<dlv_doc::AnimFormat>) {
        use dlv_doc::animsave::AnimFormat;

        let Some(state) = &self.edit else { return };
        let path = state.path.clone();
        let edit = state.doc.clone();
        let Some(anim) = self.library.animation(&path).cloned() else {
            self.toasts.notify("Nothing to save".to_string(), true);
            return;
        };
        let format = format.unwrap_or_else(|| AnimFormat::same_as(&path));
        // The one loss this pipeline has, said out loud rather than found out
        // later: AV1 has no alpha channel here.
        if !format.keeps_alpha() && dlv_doc::animsave::has_transparency(&anim) {
            self.toasts.notify(
                "avif has no transparency — the clear areas will be white".to_string(),
                false,
            );
        }
        self.ensure_saver();
        let Some(saver) = &mut self.saver else { return };
        let (dest, overwrite) = resolve(saver, &path, dest, format.ext(), self.screenshot.as_ref());
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let overwritten = overwrite.then(|| dest.clone());
        let job = crate::export::Job::Animated(Box::new(crate::export::AnimJob {
            dest,
            format,
            anim,
            // An animation carries no EXIF here — `animated.rs` decodes
            // every format to upright RGBA and `AnimState` draws it with
            // `Orientation::Normal`, so the bake must not rotate either.
            orientation: dlv_doc::Orientation::Normal,
            edit,
            overwrite,
        }));
        self.submit_save(job, overwritten, true, format!("Saving {name}…"));
    }

    /// The frame that is on screen right now, as a still (§6 M6's export
    /// extra). Genuinely useful: it is how you get one picture out of a
    /// twelve-frame reaction gif, and it goes through the *still* bake, which
    /// is the same bake each animated frame goes through anyway.
    fn save_current_frame(&mut self, format: dlv_doc::save::Format, dest: Dest) {
        let Some(state) = &self.edit else { return };
        let path = state.path.clone();
        let edit = state.doc.clone();
        let Some(anim) = self.library.animation(&path).cloned() else {
            self.toasts.notify("Nothing to save".to_string(), true);
            return;
        };
        let index = self
            .anim
            .as_ref()
            .map(|a| anim.frame_at(a.elapsed(Instant::now())))
            .unwrap_or(0);
        let Some(frame) = anim.frames.get(index) else {
            self.toasts.notify("Nothing to save".to_string(), true);
            return;
        };
        let still = std::sync::Arc::new(crate::state::Frame {
            width: anim.width,
            height: anim.height,
            rgba: frame.rgba.clone(),
            orientation: dlv_doc::Orientation::Normal,
            kind: DocKind::Still,
            raw: None,
            profile: None,
        });
        self.ensure_saver();
        let Some(saver) = &mut self.saver else { return };
        let (dest, overwrite) = resolve(saver, &path, dest, format.ext(), self.screenshot.as_ref());
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let overwritten = overwrite.then(|| dest.clone());
        let job = crate::export::Job::Still(crate::export::StillJob {
            dest,
            format,
            frame: still,
            edit,
            overwrite,
            exif_from: Some(path),
        });
        self.submit_save(
            job,
            overwritten,
            false,
            format!("Saving frame {} as {name}…", index + 1),
        );
    }

    /// `Alt`+`s`: the frame on screen, as a picture, edits and all.
    ///
    /// One command over four kinds of document, because "the frame I am
    /// looking at" is a sentence that means something for all of them: for a
    /// clip it is a decode at the playhead, for an animated still it is
    /// whichever frame the loop is on, and for a photograph it is simply the
    /// file — `s` already saves that, so this is `s` with a shorter name
    /// rather than an error about pressing the wrong key.
    pub(super) fn save_frame(&mut self) {
        match self.edit_kind() {
            Some(DocKind::Video) => {
                self.save_video_frame(dlv_doc::save::Format::Png, Dest::Versioned)
            }
            Some(DocKind::AnimatedStill) => {
                self.save_current_frame(dlv_doc::save::Format::Png, Dest::Versioned)
            }
            Some(DocKind::Still) => self.save_edits(Dest::Versioned, None),
            Some(DocKind::Audio) => self
                .toasts
                .notify("A sound file has no frame to save".to_string(), false),
            // A page *is* a picture, and `Alt`+`s` writes the one on screen
            // with the image tab's own defaults (§6 M9): png, 300 dpi, the
            // marks and the crop baked in.
            Some(DocKind::Pdf) => self.save_pages(
                dlv_doc::save::Format::Png,
                false,
                dlv_doc::pdfsave::DPI_DEFAULT,
                Dest::Versioned,
            ),
            // `Alt`+`s` on a model is `s`: the only picture a model has is
            // the view, which is what `s` already writes.
            Some(DocKind::Model) => self.save_edits(Dest::Versioned, None),
            Some(DocKind::Svg) | Some(DocKind::Font) | None => {}
        }
    }

    /// **The one export that is not baked from the source** (§6 M11).
    ///
    /// A mesh has no source pixels, so the picture is *made*: the same pass
    /// that drew the window runs again at `scale` times its size into an
    /// offscreen target, is read back, and is handed to `dlv_doc::save`'s
    /// ordinary still bake with the annotations scaled to match. Everything
    /// downstream — the encoder, the versioned name, the toast, the cancel —
    /// is the still path exactly, which is the whole reason the readback lands
    /// here rather than in a job kind of its own.
    ///
    /// The render happens on the event loop rather than on the save worker,
    /// unlike a video frame's: what is being photographed is *this* camera,
    /// and a camera the hand can still move is not a thing to hand across a
    /// thread.
    fn save_model_image(&mut self, format: dlv_doc::save::Format, scale: u32, dest: Dest) {
        self.ensure_save_session();
        let Some(state) = &self.edit else { return };
        let path = state.path.clone();
        // The marks were drawn on the 1× view; at 4× they have to grow with it
        // or the arrow is a hairline on a picture four times the size.
        let edit = state.doc.scaled(scale as f32);
        let rendered = match (&self.model, &self.gfx) {
            (Some(view), Some(gfx)) => view.render_scaled(&gfx.device, &gfx.queue, scale),
            _ => Err("no model on screen".to_string()),
        };
        let (width, height, rgba) = match rendered {
            Ok(out) => out,
            Err(e) => {
                self.toasts.notify(format!("Save failed: {e}"), true);
                return;
            }
        };
        self.ensure_saver();
        let Some(saver) = &mut self.saver else { return };
        let (dest, overwrite) = resolve(saver, &path, dest, format.ext(), self.screenshot.as_ref());
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let overwritten = overwrite.then(|| dest.clone());
        let job = crate::export::Job::Still(crate::export::StillJob {
            dest,
            format,
            frame: Arc::new(Frame {
                width,
                height,
                rgba,
                // A GPU readback is already the right way up and the right way
                // round; there is no EXIF in a mesh.
                orientation: Orientation::Normal,
                kind: DocKind::Still,
                raw: None,
                profile: None,
            }),
            edit,
            overwrite,
            // A render has no camera behind it, and the mesh no EXIF.
            exif_from: None,
        });
        self.submit_save(job, overwritten, true, format!("Saving {name}…"));
    }

    /// **The turntable** (§6 M14): one full turn of the model, rendered frame
    /// by frame on the save worker and piped to ffmpeg.
    ///
    /// The camera, the scene and the section plane are read *here*, on the
    /// event loop, and handed over as values — so orbiting on while the turn
    /// encodes cannot change what is being written, which is the rule every
    /// other save in this app already follows. The *rendering* is the worker's,
    /// unlike `save_model_image`'s: a hundred frames of readback would freeze
    /// the window for as many seconds, and unlike a single picture there is
    /// nothing about a turn that the hand can still be moving.
    fn save_turntable(
        &mut self,
        format: crate::turntable::TurnFormat,
        seconds: u32,
        motion: crate::turntable::Motion,
        dest: Dest,
    ) {
        self.ensure_save_session();
        let Some(state) = &self.edit else { return };
        let path = state.path.clone();
        let Some(view) = &self.model else {
            self.toasts.notify("No model on screen".to_string(), true);
            return;
        };
        let (size, scale) = crate::turntable::render_size(view.size, format);
        // The marks were drawn on the view's own pixels; a capped render is a
        // smaller picture and they come down with it (`EditDoc::scaled`).
        let edit = state.doc.scaled(scale);
        let plan = crate::turntable::Plan {
            dest: PathBuf::new(),
            scene: view.scene.clone(),
            orbit: view.camera(),
            section: view.section,
            reveal: view.reveal(),
            wire: view.wire(),
            size,
            seconds,
            format,
            motion,
            edit,
        };
        let Some((device, queue)) = self
            .gfx
            .as_ref()
            .map(|g| (g.device.clone(), g.queue.clone()))
        else {
            return;
        };
        self.ensure_saver();
        let Some(saver) = &mut self.saver else { return };
        let (dest, _) = resolve(saver, &path, dest, format.ext(), self.screenshot.as_ref());
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let plan = crate::turntable::Plan { dest, ..plan };
        let job = crate::export::Job::Turntable(Box::new(crate::export::TurntableJob {
            plan,
            device,
            queue,
        }));
        // A print is not a turn, and the word that goes past says which one is
        // running — the same word the transport's own toast uses.
        let toast = match motion {
            crate::turntable::Motion::Print => format!("Printing {name}…"),
            crate::turntable::Motion::Turntable => format!("Turning {name}…"),
        };
        self.submit_save(job, None, true, toast);
    }

    /// The clip's current frame, queued as a decode-then-bake on the save
    /// worker. The playhead is read *here*, on the event loop, so the frame
    /// that is saved is the frame that was showing when the key was pressed
    /// and not wherever playback has run on to by the time the worker starts.
    fn save_video_frame(&mut self, format: dlv_doc::save::Format, dest: Dest) {
        let Some((_, at)) = self.edit_clip() else {
            self.toasts.notify("Nothing to save".to_string(), true);
            return;
        };
        let Some(state) = &self.edit else { return };
        let (src, mut edit) = (state.path.clone(), state.doc.clone());
        // One frame is one moment, so it carries the annotations that are on
        // screen at that moment and no others. The still bake has no clock to
        // ask, which is why the filtering happens here.
        edit.annots.retain(|a| a.visible_at(Some(at)));
        let Some((device, queue)) = self
            .gfx
            .as_ref()
            .map(|g| (g.device.clone(), g.queue.clone()))
        else {
            return;
        };
        self.ensure_saver();
        let Some(saver) = &mut self.saver else { return };
        // A frame is never an overwrite of the clip it came out of: the two
        // are different kinds of file, and `-vN` beside it is the only answer
        // that is not a lie about what was replaced.
        let (dest, _) = resolve(saver, &src, dest, format.ext(), self.screenshot.as_ref());
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let job = crate::export::Job::VideoFrame(Box::new(crate::export::VideoFrameJob {
            dest,
            format,
            src,
            at_us: at,
            edit,
            device,
            queue,
        }));
        let toast = format!("Saving frame at {} as {name}…", ui::transport::timecode(at));
        self.submit_save(job, None, false, toast);
    }

    /// Why the "trim only (no re-encode)" row is unavailable, or `None` when it
    /// can be used. A copy copies: anything that changes a pixel — or a sample
    /// — has to be encoded, and `-c copy` hands the source's own packets
    /// through untouched.
    ///
    /// This used to be `C`'s refusal toast. It is a *label on a row* now, which
    /// is the same fact said before you press the key instead of after.
    fn copy_block(&self) -> Option<&'static str> {
        let state = self.edit.as_ref()?;
        if !state.doc.annots.is_empty() {
            return Some("needs a re-encode: annotations");
        }
        if state.doc.crop.is_some() {
            return Some("needs a re-encode: crop");
        }
        // A container *can* carry a rotation as metadata, and this row cannot
        // use that: `-c copy` with a display matrix written over the top would
        // produce a file that some players turn and some do not, which is a
        // worse answer than an honest re-encode. The rotation goes into the
        // pixels or it does not go in.
        if state.doc.orient != Orientation::Normal {
            return Some("needs a re-encode: rotation");
        }
        if !state.doc.grade.is_identity() {
            return Some("needs a re-encode: grade");
        }
        // A gain is not a pixel, but it is still a re-encode.
        if state.doc.gain_db != 0.0 {
            return Some("needs a re-encode: gain");
        }
        None
    }

    /// Queue a video or audio save. One place builds the [`Plan`], so `s`,
    /// `S`, `C` and the export dialog cannot disagree about what a save is.
    ///
    /// [`Plan`]: crate::videoexport::Plan
    fn save_clip(
        &mut self,
        dest: Dest,
        container: crate::videoexport::Container,
        mode: crate::videoexport::Mode,
        mute: bool,
        crf: u8,
        audio_q: u8,
    ) {
        use crate::videoexport::{Container, Plan};

        let Some((info, _)) = self.edit_clip() else {
            self.toasts.notify("Nothing to save".to_string(), true);
            return;
        };
        let Some(state) = &self.edit else { return };
        let path = state.path.clone();
        let doc = state.doc.clone();
        let segments = dlv_doc::trim::kept_segments(info.duration_us, doc.trim, &doc.cuts);
        if segments.is_empty() {
            self.toasts
                .notify("Nothing to save: every frame is cut".to_string(), true);
            return;
        }
        let has_video = info.has_video && !matches!(container, Container::Audio(_));
        self.ensure_saver();
        let Some(saver) = &mut self.saver else { return };
        let (dest, overwrite) = resolve(
            saver,
            &path,
            dest,
            container.ext(),
            self.screenshot.as_ref(),
        );
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let overwritten = overwrite.then(|| dest.clone());
        let plan = Plan {
            src: path.clone(),
            dest,
            segments,
            duration_us: info.duration_us,
            crop: doc.crop,
            // The container's turn with the edit's on top — the same
            // composition the texture on screen draws through, so the frame
            // that comes out is the frame that was previewed. The walk decodes
            // the file itself, so nothing else applies the display matrix.
            orient: info.orientation.then(doc.orient),
            grade: doc.grade,
            // Each one carries its own window, in source microseconds — the
            // same clock `segments` are cut on, so a frame that survives the
            // trim carries whatever was over it when it was previewed.
            annots: doc.annots.clone(),
            source_size: (info.width.max(2), info.height.max(2)),
            fps: info.fps,
            has_video,
            // The mute toggle is the one edit that reaches the file by
            // *removing* a stream rather than changing one, which is why it
            // survives the stream copy (`-an`) as well as the re-encode.
            has_audio: info.has_audio && !mute,
            gain_db: doc.gain_db,
            container,
            video_crf: crf,
            audio_q,
            mode,
        };
        // The device is only cloned for the walk that needs it — the stream
        // copy and an audio save never touch the GPU.
        let (device, queue) = match (
            has_video && mode == crate::videoexport::Mode::Exact,
            &self.gfx,
        ) {
            (true, Some(gfx)) => (Some(gfx.device.clone()), Some(gfx.queue.clone())),
            _ => (None, None),
        };
        let job = crate::export::Job::Video(Box::new(crate::export::VideoJob {
            plan,
            overwrite,
            device,
            queue,
        }));
        self.submit_save(job, overwritten, true, format!("Saving {name}…"));
    }

    /// Is a save running that writes over `path`? Its bytes are the app's
    /// own, so the watcher leaves the file alone until it lands.
    pub(super) fn saving_over(&self, path: &Path) -> bool {
        self.pending_saves
            .iter()
            .any(|p| p.overwrite.as_ref().is_some_and(|(to, _)| to == path))
    }

    /// The end every save shares: hand `job` to the worker, remember what it
    /// was made from (`PendingSave`), and say that it is running.
    ///
    /// `overwritten` is the file the job replaces, when it replaces one.
    /// `cleans` is whether the job stands for the whole session: when it
    /// lands with the session unchanged, the session is saved. Nothing is
    /// marked saved here — a save that is still running, or that fails, has
    /// put nothing on disk.
    fn submit_save(
        &mut self,
        job: crate::export::Job,
        overwritten: Option<PathBuf>,
        cleans: bool,
        toast: String,
    ) {
        if self.saver.is_none() {
            return;
        }
        // Taken before the job goes, so the worker cannot have written yet. A
        // session with no link never put the entry on, and the fingerprint
        // comes from the file itself.
        let linked = overwritten.as_ref().and_then(|dest| {
            self.stored
                .as_ref()
                .filter(|l| &l.path == dest)
                .map(|l| l.fingerprint)
        });
        let carry = overwritten.is_some() && linked.is_none();
        let overwrite = overwritten.map(|dest| {
            let fingerprint = match linked {
                Some(fp) => Some(fp),
                None => dlv_doc::store::Fingerprint::of(&dest).ok(),
            };
            (dest, fingerprint)
        });
        let Some(saver) = &mut self.saver else { return };
        let seq = saver.submit(job);
        let session = self.edit.as_ref().map(|s| (s.path.clone(), s.doc.clone()));
        self.pending_saves.push(PendingSave {
            seq,
            session,
            cleans,
            overwrite,
            carry,
            reveal: false,
        });
        // `s s` answering the unsaved-edits question: what it asked about
        // waits for this save.
        if cleans && self.hold_asked() {
            return;
        }
        // A save that does not stand for the session answers nothing, and
        // its notice takes the question's place: the question goes with it.
        self.nav_confirm = None;
        self.saving_toast(toast);
    }

    /// `s o`: save a new version, and show it in the file manager once it
    /// has landed. The request rides on the save's own record, so another
    /// save landing first does not answer it.
    pub(super) fn save_and_reveal(&mut self) {
        let before = self.pending_saves.len();
        self.save_edits(Dest::Versioned, None);
        for pending in self.pending_saves.iter_mut().skip(before) {
            pending.reveal = true;
        }
    }

    /// Is a save of the session on screen still running? A navigation then
    /// waits for it (`App::guard_navigation`).
    pub(super) fn saving_session(&self) -> bool {
        let Some(state) = &self.edit else {
            return false;
        };
        self.saver.as_ref().is_some_and(Saver::is_busy)
            && self
                .pending_saves
                .iter()
                .any(|p| p.cleans && p.doc_for(&state.path).is_some())
    }

    /// Is a cleaning save running that holds the session exactly as it is
    /// now? Leaving then loses nothing once it lands.
    pub(super) fn saving_as_is(&self) -> bool {
        let Some(state) = &self.edit else {
            return false;
        };
        self.saver.as_ref().is_some_and(Saver::is_busy)
            && self
                .pending_saves
                .iter()
                .any(|p| p.cleans && p.doc_for(&state.path) == Some(&state.doc))
    }

    /// The save worker, built on the first save of the session.
    pub(super) fn ensure_saver(&mut self) {
        if self.saver.is_some() {
            return;
        }
        let waker = self.library.waker_handle();
        self.saver = Some(Saver::new(std::sync::Arc::new(move || {
            if let Some(w) = waker.get() {
                w();
            }
        })));
    }

    /// The notice a save puts up the moment it is submitted.
    ///
    /// Sticky, because a save that is still running is a *state* and not an
    /// event — an avif still is seconds and a clip is minutes, and a notice
    /// that faded after two of them would be describing something that is
    /// still true. And it carries the Cancel, because this toast is the only
    /// thing on screen that knows a save is happening at all.
    pub(super) fn saving_toast(&mut self, message: String) {
        self.toasts.notify_sticky_with(
            format!("{message} · Esc to cancel"),
            false,
            &[("Cancel", ui::toast::ToastAction::Cancel, true)],
        );
    }

    /// Stop whatever is being written. Nothing is left behind: every writer in
    /// the tree is temp-then-rename, so a canceled save never replaced a good
    /// file with half of one and never created a new one at all.
    ///
    /// `false` when there was nothing to stop — which is what lets `Esc` fall
    /// through to its next meaning rather than being swallowed by a save that
    /// finished while the key was on its way.
    pub(super) fn cancel_saves(&mut self) -> bool {
        let Some(saver) = &mut self.saver else {
            return false;
        };
        if !saver.is_busy() {
            return false;
        }
        saver.cancel_all();
        // Calling the save off is also "never mind, stay here".
        self.quit_after_save = false;
        self.held_leave = None;
        // The worker answers with `Canceled` (or `PrintCanceled`) and that
        // is what writes the toast; saying so here as well would be two
        // messages for one press.
        true
    }

    /// A finished save: the toast, and — for an overwrite — throwing away both
    /// the decoded pixels and the edits, because the file on disk now *is* the
    /// edit and applying it twice would double it. Only the edits of the
    /// session that was saved, though, and only as they were saved: a session
    /// on another file, or one that has moved on since, is left alone
    /// ([`session_after_save`]).
    pub(super) fn finish_save(&mut self, seq: u64, done: crate::export::Done) {
        self.settle_save(seq, &done);
        if !matches!(done, crate::export::Done::Progress { .. }) {
            self.finish_quit(&done);
        }
    }

    fn settle_save(&mut self, seq: u64, done: &crate::export::Done) {
        if matches!(done, crate::export::Done::Progress { .. }) {
            // A running encode is a state: it is still running, and it will go
            // on running. The percentage used to expire two seconds after the
            // last update, so a minute-long video export spent most of its
            // life looking like nothing was happening. The next `Progress`
            // replaces this, and the `Ok` at the end retires it.
            //
            // It is also the only place a save can be called off, so the
            // notice carries the button that does it — and says which key does
            // the same thing, because a minutes-long encode is exactly the
            // moment nobody wants to go looking for the mouse.
            let then = self.waiting_tail().unwrap_or("Esc to cancel");
            self.toasts.notify_sticky_with(
                format!("{} · {then}", done.message()),
                false,
                &[("Cancel", ui::toast::ToastAction::Cancel, true)],
            );
            return;
        }
        // However it ended, the job is over, and so is its record.
        let pending = self
            .pending_saves
            .iter()
            .position(|p| p.seq == seq)
            .map(|i| self.pending_saves.remove(i));
        // A print wrote nothing the app has to know about: no file to index,
        // no edits it has made permanent, no session it has cleaned. The toast
        // is the whole of it.
        if matches!(
            done,
            crate::export::Done::Printed { .. }
                | crate::export::Done::PrintFailed(_)
                | crate::export::Done::PrintCanceled { .. }
        ) {
            self.toasts.notify(done.message(), done.is_error());
            return;
        }
        // What this end means for a departure held on the session's saves,
        // and for the unsaved-edits question ([`after_save`]).
        let session = self.edit.as_ref().map(|s| s.path.clone());
        let cleans_session = |p: &PendingSave| {
            p.cleans
                && session
                    .as_ref()
                    .is_some_and(|path| p.doc_for(path).is_some())
        };
        let cleans = pending.as_ref().is_some_and(cleans_session);
        let left = self.pending_saves.iter().any(cleans_session);
        let landed = matches!(done, crate::export::Done::Ok { .. });
        let mut leaving = None;
        match after_save(landed, cleans, left) {
            AfterSave::Keep => {}
            AfterSave::Go => leaving = self.held_leave.take(),
            AfterSave::Drop => {
                self.held_leave = None;
                self.nav_confirm = None;
            }
        }
        // Canceled or failed: nothing was written, so there is no file to
        // re-read and no session to reconcile. The session was never marked
        // saved for it, so it is as dirty as it was, and its `s o` goes with
        // its record.
        let mut later_edits = false;
        if let crate::export::Done::Ok {
            dest,
            dests,
            overwrite,
            ..
        } = done
        {
            later_edits = self.land_save(pending.as_ref(), dest, dests, *overwrite);
        }
        self.toast_save_end(done, later_edits);
        // A departure held for the session's saves goes now that the last of
        // them has landed — into a view that would take the key that asked
        // for it. With a card up, a field being typed in or a drag under
        // way, it is dropped instead. It goes through the leave guard again,
        // which asks about anything edited since.
        if let Some(leaving) = leaving {
            if self.takes_departure() {
                self.proceed(leaving);
            }
        }
    }

    /// What is waiting on the running saves, as the end of a notice: the
    /// window, or a departure. `None` when nothing is.
    fn waiting_tail(&self) -> Option<&'static str> {
        if self.quit_after_save {
            Some("closes when it's done")
        } else if self.held_leave.is_some() {
            Some("moves on when it's done · press again to go now")
        } else {
            None
        }
    }

    /// The notice for a save that has ended. While something still waits on
    /// other saves, its notice stays: a landing is not news then, and a
    /// failure says so with the wait still in it.
    fn toast_save_end(&mut self, done: &crate::export::Done, later_edits: bool) {
        // This notice takes the place of an unsaved-edits question, and a
        // question nobody can see must not still be arming keys.
        self.nav_confirm = None;
        let busy = self.saver.as_ref().is_some_and(Saver::is_busy);
        let waiting = self.held_leave.is_some() || (self.quit_after_save && busy);
        match self.waiting_tail().filter(|_| waiting) {
            Some(tail) if done.is_error() => self.toasts.notify_sticky_with(
                format!("{} · {tail}", done.message()),
                true,
                &[("Cancel", ui::toast::ToastAction::Cancel, true)],
            ),
            Some(_) => self.hold_toast(),
            None if later_edits => self
                .toasts
                .notify("Saved; later edits are still unsaved".to_string(), false),
            None => self.toasts.notify(done.message(), done.is_error()),
        }
    }

    /// A save that has landed at `dest`: index what it wrote, answer its
    /// `s o`, and reconcile the session on screen with it. `true` when the
    /// session was edited after the save was asked for and is still unsaved.
    fn land_save(
        &mut self,
        pending: Option<&PendingSave>,
        dest: &Path,
        dests: &[PathBuf],
        overwrite: bool,
    ) -> bool {
        // A file that was written next to the one on screen is now one of its
        // siblings, and `←`/`→` have to know that: the folder was indexed when
        // it was opened, and the save is the one change to it the viewer made
        // itself. Only this folder — an export somewhere else is not part of
        // the sequence being walked — and only names the index would have
        // taken (`.dlvsig` and friends are written here too).
        self.index_saved(dests);
        // `s o`: the file exists now, which is the first moment it could be
        // pointed at.
        if pending.is_some_and(|p| p.reveal) {
            self.reveal_file(dest.to_path_buf());
        }
        let dest = dest.to_path_buf();
        if overwrite {
            self.library.forget(&dest);
            self.forget_meta(&dest);
            // The graded texture was made from the old pixels — when they are
            // the ones on screen.
            if dest == self.path() {
                self.close_grade();
            }
        }
        // An overwrite is the business of a session on its file whatever it
        // was made from; any other save only of the session it stands for.
        let submitted = pending
            .filter(|p| p.cleans || overwrite)
            .and_then(|p| p.session.as_ref())
            .map(|(path, doc)| (path.as_path(), doc));
        let session = self.edit.as_ref().map(|s| (s.path.as_path(), &s.doc));
        let mut later_edits = false;
        let settled = session_after_save(session, submitted, overwrite.then_some(dest.as_path()));
        match settled {
            Settled::Saved => {
                if let Some(state) = &mut self.edit {
                    if overwrite {
                        state.doc = Default::default();
                        state.history.clear();
                        // Nothing the file holds is in the session now.
                        state.baked = false;
                    }
                    state.saved = true;
                }
            }
            Settled::LaterEdits => {
                if let Some(state) = &mut self.edit {
                    state.saved = false;
                    later_edits = !state.doc.is_clean();
                    // What the save baked is in the file now and still in
                    // the session, in its document or its undo history.
                    if overwrite && state.path == dest {
                        state.baked = true;
                    }
                }
            }
            Settled::Untouched => {}
        }
        if overwrite {
            let ours = pending.filter(|p| p.overwrite.as_ref().is_some_and(|(to, _)| *to == dest));
            let was = ours
                .and_then(|p| p.overwrite.as_ref())
                .and_then(|(_, fingerprint)| *fingerprint);
            // A save that never put the entry on, and what it baked.
            let carried = ours.filter(|p| p.carry).map(|p| match p.doc_for(&dest) {
                Some(doc) => doc.clone(),
                None => dlv_doc::edit::EditDoc::default(),
            });
            self.store_overwritten(&dest, was, carried.as_ref());
            if dest == self.path() {
                // A document's pages are **textures**, and the reload is about
                // to build a second set of them: the old ones go now, through
                // the one function that unregisters them, or the frames until
                // the new page lands are drawn from ids that no longer exist.
                // The page number is kept and handed to the new view.
                self.restore_page = self.vector.as_ref().map(|v| v.page);
                self.close_vector();
                // The transport is keyed on the path, and an overwrite does not
                // change the path: `Player::open` sees the file it already has
                // open and returns, so the decoder, the duration and the frames
                // would all still be the *old* file's until you navigated away
                // and back. Closing first makes the reload a real reopen — for
                // an audio-only document too, where there is no picture to give
                // it away.
                if let (Some(player), Some(gfx)) = (&mut self.player, &mut self.gfx) {
                    player.close(&mut gfx.renderer);
                    // Closing freed the converted frame's texture; nothing may
                    // go on holding that id (the trap `close_vector` avoids).
                    if self.outgoing.as_ref().is_some_and(|t| t._handle.is_none()) {
                        self.outgoing = None;
                    }
                }
                self.library.request(&dest);
                self.image = None;
                self.swapped_at = None;
            }
        }
        later_edits
    }

    /// Fold files the viewer has just written into the folder's index, so that
    /// `←`/`→` reach them without reopening anything.
    ///
    /// The sibling list is a listing taken once, when the file was opened, and
    /// a save is the one change to that folder the viewer makes itself — a
    /// `-v1` written and then unreachable is the viewer disagreeing with its
    /// own file manager about what is in the folder. So the new names go in
    /// where a fresh listing would have put them, and nothing else moves: the
    /// file on screen stays on screen (`Siblings::add`), because saving is not
    /// navigating.
    ///
    /// Two things are *not* indexed, and both for the reason the original
    /// listing did not take them: a file written to another folder (the Save-as
    /// card can send one anywhere, and it is not part of the sequence being
    /// walked), and a name the index does not claim — the `.dlvsig` beside a
    /// signed PDF is written here too and is not something to look at.
    fn index_saved(&mut self, dests: &[PathBuf]) {
        // Both sides of the comparison, resolved the same way: the listing's
        // paths came through `canonicalize` and a destination's did not, so
        // `/home/me/pics` and a symlinked `~/pics` would otherwise read as two
        // different folders and the save would vanish.
        fn canonical(p: &Path) -> PathBuf {
            p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
        }
        let Some(dir) = self
            .siblings
            .current()
            .and_then(Path::parent)
            .map(canonical)
        else {
            return;
        };
        let mut added = false;
        for dest in dests {
            if !dlv_doc::siblings::is_openable(dest) {
                continue;
            }
            if dest.parent().map(canonical).as_ref() != Some(&dir) {
                continue;
            }
            added |= self.siblings.add(dest);
        }
        if added {
            // A new file may now be the one `→` lands on, and the whole point
            // of the preload is that it has already been decoded when it does.
            self.preload_neighbors();
        }
    }

    /// The Save-as dialog's own keyboard (§5 `S`).
    ///
    /// Two axes, and they do not overlap: `↑`/`↓` move between *settings* —
    /// wrapping at both ends — and `←`/`→` move between the options *within*
    /// the focused one. `Tab` walks the same way `↓` does, because a card with
    /// a text field in it is a form and `Tab` is what a form answers to.
    ///
    /// `r` and `R` mean here what they mean everywhere else in the app: the
    /// name, and the name with its stem cleared. They are the one shortcut
    /// that jumps rather than steps, because the file name is the field you
    /// most often open this dialog *for*.
    ///
    /// `Esc` from the name field goes back to the form rather than closing:
    /// the field is where a typo happens, and losing the whole dialog to one
    /// is the wrong size of undo.
    pub(super) fn route_save_as(&mut self, ctx: &egui::Context) {
        use egui::Key;
        use ui::saveas::Stop;

        let k = ctx.input(|i| SaveAsKeys {
            down: i.key_pressed(Key::ArrowDown) || (i.key_pressed(Key::Tab) && !i.modifiers.shift),
            up: i.key_pressed(Key::ArrowUp) || (i.key_pressed(Key::Tab) && i.modifiers.shift),
            left: i.key_pressed(Key::ArrowLeft),
            right: i.key_pressed(Key::ArrowRight),
            space: i.key_pressed(Key::Space),
            enter: i.key_pressed(Key::Enter),
            esc: i.key_pressed(Key::Escape),
            rename: i.key_pressed(Key::R) && !i.modifiers.shift,
            rename_fresh: i.key_pressed(Key::R) && i.modifiers.shift,
            reset: i.key_pressed(Key::Num0),
        });
        // With the field focused, every printable key and both horizontal
        // arrows belong to what is being typed — including `r`.
        let Some(on_name) = self.saveas.as_ref().map(|d| d.focus == Stop::Name) else {
            return;
        };
        // Both of these need the versioned name, which the app has to compute
        // — so they happen before the borrow the rest of the routing holds.
        // `0` is the same key that resets the edits themselves, meaning the
        // same thing one level in: everything back to what `s` would do.
        if !on_name && k.reset {
            self.save_as_reset();
        }
        if !on_name && k.rename {
            self.save_as_reset_name();
        }
        let Some(d) = &mut self.saveas else { return };
        if k.down {
            d.step_focus(1);
        } else if k.up {
            d.step_focus(-1);
        }
        if !on_name {
            if k.left {
                d.step_value(-1);
            } else if k.right {
                d.step_value(1);
            } else if k.space && !matches!(d.focus, Stop::Name) {
                // The space bar is the other way to press whatever is focused.
                match d.focus {
                    Stop::Save => {
                        self.commit_save_as();
                        return;
                    }
                    _ => d.step_value(1),
                }
            } else if k.rename_fresh {
                d.clear_name();
            }
        }
        if k.esc {
            // Esc out of a name you have *typed* goes back to the form rather
            // than closing: the field is where a typo happens, and losing the
            // whole dialog to one is the wrong size of undo. An untouched name
            // has nothing to protect, so — since the dialog now opens focused
            // on it — `S` then `Esc` stays one press.
            if on_name && d.name_edited {
                d.focus = Stop::Format;
            } else {
                self.saveas = None;
            }
            return;
        }
        // Enter saves from anywhere on the card, focused on the button or not:
        // the button is there for the hand on the mouse, not instead of the
        // key that was already doing the job.
        if k.enter {
            self.commit_save_as();
        }
    }

    /// The text tool's field (§4.5: "egui TextEdit overlay at click point").
    ///
    /// Save-as: the card by the painter, and the name field as a real egui
    /// widget on top of it — text entry wants a caret, a selection and an IME,
    /// and none of that is worth hand-rolling (the rename field made the same
    /// call, for the same reason).
    ///
    /// The field only holds egui's focus while the walk is standing on it, so
    /// pressing `w` two stops higher up does not type a `w` into a file name.
    pub(super) fn draw_save_as(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        area: egui::Rect,
    ) {
        use ui::saveas::Stop;

        self.tick_save_as();
        let now = Instant::now();
        let Some(d) = &mut self.saveas else { return };
        // The bands are pointed at the current state *before* the layout reads
        // them, and a card that is still moving asks for the next frame — the
        // event loop is otherwise idle while a modal is up.
        d.tick_anim(now);
        if d.animating(now) {
            ui.ctx().request_repaint();
        }
        let layout = ui::saveas::draw(painter, area, d, &self.hovers, now);
        let focused = d.focus == Stop::Name;
        let response = ui.put(
            // Inset rather than a widget margin: `ui::put` justifies the
            // widget into the rect it is given, and a margin inside a
            // justified field is a margin the text can be pushed back through.
            layout.name.shrink2(egui::vec2(11.0, 0.0)),
            egui::TextEdit::singleline(&mut d.name)
                .font(egui::FontId::proportional(13.0))
                .vertical_align(egui::Align::Center)
                .margin(egui::Margin::ZERO)
                // egui's own frame is a square-cornered plate of its own, and
                // it was landing on top of the rounded one drawn underneath —
                // which is why the field looked squarer than the pickers above
                // it however round the plate was made.
                .frame(egui::Frame::NONE)
                .desired_width(f32::INFINITY),
        );
        if response.changed() {
            d.name_edited = true;
            d.error = None;
        }
        if focused {
            if !response.has_focus() {
                response.request_focus();
            }
            // The caret goes at the end of the stem, just before the dot —
            // that is the edit people actually make, and it is set on the
            // first frame the field genuinely has focus, because egui places
            // its own the moment it gains focus and would overwrite ours.
            if d.field_fresh && response.has_focus() {
                d.field_fresh = false;
                if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), response.id) {
                    let at = egui::text::CCursor::new(d.caret.min(d.name.chars().count()));
                    state
                        .cursor
                        .set_char_range(Some(egui::text::CCursorRange::one(at)));
                    state.store(ui.ctx(), response.id);
                    ui.ctx().request_repaint();
                }
            }
        } else if response.has_focus() {
            response.surrender_focus();
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// Where a save goes is the *key's* decision, made in one place: `s` never
    /// overwrites, `Ctrl`+`s` always does, and a typed name overwrites exactly
    /// when it names the file the viewer is looking at — which is the one case
    /// where the toast has to read "Overwrote" rather than "Saved".
    #[test]
    fn a_destination_decides_whether_a_save_replaces_anything() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("shot.png");
        let mut saver = Saver::new(std::sync::Arc::new(|| {}));

        let (dest, overwrite) = resolve(&mut saver, &source, Dest::Versioned, "png", None);
        assert_eq!(dest, dir.path().join("shot-v1.png"));
        assert!(!overwrite);
        // …and it reserved that name, so the next one is not also `-v1`.
        let (dest, _) = resolve(&mut saver, &source, Dest::Versioned, "png", None);
        assert_eq!(dest, dir.path().join("shot-v2.png"));

        assert_eq!(
            resolve(&mut saver, &source, Dest::Overwrite, "png", None),
            (source.clone(), true)
        );
        // A typed name beside the file is a new file…
        assert_eq!(
            resolve(
                &mut saver,
                &source,
                Dest::Exact(dir.path().join("for-the-blog.avif")),
                "avif",
                None
            ),
            (dir.path().join("for-the-blog.avif"), false)
        );
        // …and the source's own name is how Save-as spells "overwrite", now
        // that `S` opens the dialog instead of replacing the file outright.
        assert_eq!(
            resolve(
                &mut saver,
                &source,
                Dest::Exact(source.clone()),
                "png",
                None
            ),
            (source, true)
        );
    }

    /// **A RAW is never written over.** `Ctrl`+`s` on one writes what `s`
    /// would — the versioned JPEG beside it — whether or not it was developed
    /// (the session's still does not enter into it), in any case of
    /// extension, and with the camera's own JPEG of the same name beside it
    /// untouched. A Save-as name that *is* the RAW goes the same way.
    #[test]
    fn an_overwrite_of_a_raw_is_a_new_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        for name in ["IMG_1.CR2", "IMG_1.JPG", "IMG_1.jpg", "IMG_2.nef"] {
            std::fs::write(dir.path().join(name), b"").expect("touch");
        }
        let mut saver = Saver::new(std::sync::Arc::new(|| {}));
        let raw = dir.path().join("IMG_1.CR2");
        let ext = dlv_doc::save::Format::same_as(&raw).ext();
        assert_eq!(ext, "jpg");

        let (dest, overwrite) = resolve(&mut saver, &raw, Dest::Overwrite, ext, None);
        assert_eq!(dest, dir.path().join("IMG_1-v1.jpg"));
        assert!(!overwrite, "the toast must not say Overwrote");
        // The next one steps on, exactly as `s` would.
        let (again, _) = resolve(&mut saver, &raw, Dest::Overwrite, ext, None);
        assert_eq!(again, dir.path().join("IMG_1-v2.jpg"));

        let (typed, overwrite) = resolve(&mut saver, &raw, Dest::Exact(raw.clone()), ext, None);
        assert_ne!(typed, raw);
        assert!(!overwrite);

        let nef = dir.path().join("IMG_2.nef");
        let (dest, overwrite) = resolve(&mut saver, &nef, Dest::Overwrite, "jpg", None);
        assert_eq!((dest, overwrite), (dir.path().join("IMG_2-v1.jpg"), false));

        // From a JPEG, a typed RAW name — the RAW beside it, or a new one —
        // is never written either: whatever the source, it is the versioned
        // file of the save's own format.
        let jpg = dir.path().join("IMG_1.JPG");
        for typed in ["IMG_1.CR2", "IMG_2.nef", "new.dng", "x.Cr3"] {
            let (dest, overwrite) = resolve(
                &mut saver,
                &jpg,
                Dest::Exact(dir.path().join(typed)),
                "jpg",
                None,
            );
            assert!(
                !dlv_doc::raw::is_raw_extension(&dest),
                "{typed}: {}",
                dest.display()
            );
            assert_eq!(dest.extension().and_then(|e| e.to_str()), Some("jpg"));
            assert!(!overwrite, "{typed}");
        }
        assert_eq!(
            std::fs::read(&raw).expect("read"),
            b"",
            "the RAW is untouched"
        );
    }

    /// A landed overwrite resets the session it was written from, untouched
    /// since — its edits are in the file now — and only that one: a session
    /// on another file is not touched, and one edited since keeps its edits.
    #[test]
    fn a_landed_overwrite_resets_only_the_session_it_saved() {
        let a = Path::new("/pics/a.jpg");
        let b = Path::new("/pics/b.jpg");
        let mut saved = dlv_doc::edit::EditDoc::default();
        saved.grade.exposure = 1.0;
        let over = |session, submitted| session_after_save(session, submitted, Some(a));
        assert_eq!(over(Some((a, &saved)), Some((a, &saved))), Settled::Saved);
        // The viewer moved on to b: not a's save's business, whatever b holds.
        assert_eq!(
            over(Some((b, &saved)), Some((a, &saved))),
            Settled::Untouched
        );
        let other = dlv_doc::edit::EditDoc::default();
        assert_eq!(
            over(Some((b, &other)), Some((a, &saved))),
            Settled::Untouched
        );
        assert_eq!(over(None, Some((a, &saved))), Settled::Untouched);
        // Edited after the save was asked for: kept.
        let mut later = saved.clone();
        later.grade.contrast = 1.3;
        assert_eq!(
            over(Some((a, &later)), Some((a, &saved))),
            Settled::LaterEdits
        );
        // Back on a in a session that only looks the same because nothing
        // was restored into it: still a's, and not what was saved.
        assert_eq!(
            over(Some((a, &other)), Some((a, &saved))),
            Settled::LaterEdits
        );
        // A save made with no session on the file proves nothing about one.
        assert_eq!(over(Some((a, &saved)), None), Settled::LaterEdits);
    }

    /// A landed save cleans the session only on the file it was made from,
    /// and only as it was made: one edited since stays unsaved.
    #[test]
    fn a_save_cleans_only_the_session_it_saved() {
        let a = Path::new("/pics/a.jpg");
        let b = Path::new("/pics/b.jpg");
        let mut saved = dlv_doc::edit::EditDoc::default();
        saved.grade.exposure = 1.0;
        let landed = |session, submitted| session_after_save(session, submitted, None);
        assert_eq!(landed(Some((a, &saved)), Some((a, &saved))), Settled::Saved);
        let mut later = saved.clone();
        later.grade.contrast = 1.3;
        assert_eq!(
            landed(Some((a, &later)), Some((a, &saved))),
            Settled::LaterEdits
        );
        // Another file on screen, no session, or an export that does not
        // stand for the session: not its business.
        assert_eq!(
            landed(Some((b, &saved)), Some((a, &saved))),
            Settled::Untouched
        );
        assert_eq!(landed(None, Some((a, &saved))), Settled::Untouched);
        assert_eq!(landed(Some((a, &saved)), None), Settled::Untouched);
    }

    /// Two cleaning saves of the session in flight: a frame export landing
    /// moves nothing, the first landing keeps the held departure and its
    /// notice, and the second lets it go. A cleaning save that fails drops
    /// the hold and disarms the question.
    #[test]
    fn a_held_departure_settles_with_the_sessions_saves() {
        use super::super::leaving::{Leaving, HELD};
        use crate::export::Done;
        let launch = crate::app::LaunchOptions {
            edit: false,
            info: false,
            autoplay: false,
            screenshot: None,
        };
        let mut app = App::new(None, crate::state::Library::start(None, None), launch);
        let path = Path::new("/pics/a.jpg");
        let mut state = crate::edit::EditState::new(path, crate::edit::Media::Still);
        state.doc.grade.exposure = 0.5;
        let doc = state.doc.clone();
        app.edit = Some(state);
        let pending = |seq, cleans| PendingSave {
            seq,
            session: Some((path.to_path_buf(), doc.clone())),
            cleans,
            overwrite: None,
            carry: false,
            reveal: false,
        };
        let ok = || Done::Ok {
            dest: PathBuf::from("/pics/a-v1.avif"),
            dests: Vec::new(),
            bytes: 1,
            millis: 1,
            overwrite: false,
            snap_us: None,
        };
        app.pending_saves = vec![pending(1, true), pending(2, true), pending(3, false)];
        app.held_leave = Some(Leaving::Go(1));
        app.settle_save(3, &ok());
        assert_eq!(app.held_leave, Some(Leaving::Go(1)), "a frame export");
        app.settle_save(1, &ok());
        assert_eq!(
            app.held_leave,
            Some(Leaving::Go(1)),
            "one save still running"
        );
        assert!(app.toasts.clear_sticky_if(HELD), "its notice is still up");
        app.settle_save(2, &ok());
        assert_eq!(app.held_leave, None, "the last one landed: it went");

        app.pending_saves = vec![pending(4, true)];
        app.held_leave = Some(Leaving::Go(1));
        app.nav_confirm = Some((Leaving::Go(1), Instant::now()));
        app.settle_save(4, &Done::Failed("disk full".into()));
        assert_eq!(app.held_leave, None, "dropped");
        assert!(app.nav_confirm.is_none(), "and the question disarmed");
    }

    /// A stdin screenshot's default saves are redirected to the screenshots
    /// folder under the kept file's own name — `s` and `Ctrl`+`s` alike, with
    /// the export's extension honored. A typed destination is left alone,
    /// and a file that is not the screenshot is not redirected at all.
    #[test]
    fn a_screenshot_session_redirects_the_default_saves() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let shots = tempfile::tempdir().expect("tempdir");
        let source = tmp.path().join("screenshot-2026-08-09_10-00-00.png");
        let to = shots.path().join("screenshot-2026-08-09_10-00-00.png");
        let session = (source.clone(), to.clone());
        let mut saver = Saver::new(std::sync::Arc::new(|| {}));

        assert_eq!(
            resolve(&mut saver, &source, Dest::Versioned, "png", Some(&session)),
            (to.clone(), false)
        );
        assert_eq!(
            resolve(&mut saver, &source, Dest::Overwrite, "png", Some(&session)),
            (to.clone(), false)
        );
        assert_eq!(
            resolve(&mut saver, &source, Dest::Versioned, "avif", Some(&session)),
            (to.with_extension("avif"), false)
        );
        let typed = shots.path().join("named.png");
        assert_eq!(
            resolve(
                &mut saver,
                &source,
                Dest::Exact(typed.clone()),
                "png",
                Some(&session)
            ),
            (typed, false)
        );
        let other = tmp.path().join("other.png");
        assert_eq!(
            resolve(&mut saver, &other, Dest::Overwrite, "png", Some(&session)),
            (other.clone(), true)
        );
    }

    /// animated still goes to the **animated** bake and not to the clip walk,
    /// even though it is just as much "not a still" as a video is.
    #[test]
    fn routes_by_kind() {
        use dlv_doc::DocKind as K;
        assert_eq!(SaveRoute::of(Some(K::Still)), Some(SaveRoute::Still));
        assert_eq!(
            SaveRoute::of(Some(K::AnimatedStill)),
            Some(SaveRoute::Animated),
            "an animated still must not be routed to the clip frame-walk"
        );
        assert_eq!(SaveRoute::of(Some(K::Video)), Some(SaveRoute::Clip));
        assert_eq!(SaveRoute::of(Some(K::Audio)), Some(SaveRoute::Clip));
        // A PDF's marks go into the pages themselves (§6 M7) and a drawing's
        // into its own text (§6 M12) — two documents, two answers. Only
        // "nothing open" has none.
        assert_eq!(SaveRoute::of(Some(K::Pdf)), Some(SaveRoute::Document));
        assert_eq!(SaveRoute::of(Some(K::Svg)), Some(SaveRoute::Drawing));
        assert_eq!(SaveRoute::of(None), None);
        // …and a font, which is the first kind since M4 with no save at all
        // (§6 M13): the specimen sheet is a picture the app composed, and the
        // file behind it has nowhere to put a mark.
        assert_eq!(SaveRoute::of(Some(K::Font)), None);
        // The three animated-ish kinds are genuinely three different answers —
        // the distinction the old ordering collapsed.
        assert_ne!(
            SaveRoute::of(Some(K::AnimatedStill)),
            SaveRoute::of(Some(K::Video))
        );
        assert_ne!(
            SaveRoute::of(Some(K::AnimatedStill)),
            SaveRoute::of(Some(K::Still))
        );
    }
}
