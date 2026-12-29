//! The leave guards: what a navigation or a quit does when it would lose
//! unsaved edits or cut off a save still being written.

use std::path::PathBuf;
use std::time::Instant;

use crate::edit::annotate;
use crate::export::Saver;
use crate::ui;

use super::App;

/// Where a departure held up by unsaved edits was going.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Leaving {
    /// To another file, by `App::proceed_navigation`'s offset.
    Go(i32),
    /// To a file the chooser handed back (`App::open_path`).
    Open(PathBuf),
    /// Out: the window closes.
    Quit,
}

/// What a departure does while a save of the session may be running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    /// It waits for the save.
    Held,
    /// It goes now, without asking, and the save keeps running.
    GoNow,
    /// The ordinary leave guard decides.
    Free,
}

/// What the session's saves look like at the moment of a departure.
#[derive(Debug, Clone, Copy, Default)]
struct Press {
    /// A departure is already waiting on a save: this is the second press.
    held: bool,
    /// The unsaved-edits question is up, and this press answers it.
    asked: bool,
    /// A cleaning save of the session is running.
    saving: bool,
    /// The session is exactly what a running cleaning save is writing.
    covered: bool,
    /// Leaving now would lose something.
    loses: bool,
}

/// What a departure does (`App::hold_navigation`). A press that answers the
/// question goes to the leave guard, which discards. A second press goes
/// now only when the running save holds everything the session has;
/// otherwise the leave guard asks about the rest. A first press waits for
/// a running save when leaving would lose something.
fn on_press(p: Press) -> Hold {
    if p.asked {
        return Hold::Free;
    }
    if p.held {
        return if p.covered { Hold::GoNow } else { Hold::Free };
    }
    if p.saving && p.loses {
        Hold::Held
    } else {
        Hold::Free
    }
}

/// What a save's end does to a departure held on the session's saves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AfterSave {
    /// Not a save it waits on, or not the last of them: it keeps waiting.
    Keep,
    /// The last cleaning save of the session has landed: it goes.
    Go,
    /// A cleaning save of the session failed or was called off: the held
    /// departure is dropped, and the unsaved-edits question is disarmed,
    /// so the next press asks afresh.
    Drop,
}

/// [`AfterSave`] for a save that `landed` (or did not), that `cleans` the
/// session on screen (or does not), with `left` saying whether another
/// cleaning save of the session is still running.
pub(super) fn after_save(landed: bool, cleans: bool, left: bool) -> AfterSave {
    match (cleans, landed, left) {
        (false, _, _) => AfterSave::Keep,
        (true, false, _) => AfterSave::Drop,
        (true, true, true) => AfterSave::Keep,
        (true, true, false) => AfterSave::Go,
    }
}

/// The notice for a navigation waiting on a save.
pub(super) const HELD: &str = "Still saving — moves on when it's done · press again to go now";
/// The notice for a window waiting on a save to close.
pub(super) const QUIT_HELD: &str = "Still saving — closes when it's done";

/// What of `doc` is lost when its session is left. When the edit store
/// keeps the session (`kept`), only what an entry does not hold: the form
/// answers, and the annotations unless something keeps those (`marks_kept`:
/// the entry itself, or a kept screenshot's `marks.json`).
pub(super) fn lost_on_leaving(
    doc: &dlv_doc::edit::EditDoc,
    kept: bool,
    marks_kept: bool,
) -> dlv_doc::edit::EditDoc {
    let mut lost = doc.clone();
    if kept {
        let annots = std::mem::take(&mut lost.annots);
        dlv_doc::store::StoredEdit::default().apply_to(&mut lost);
        lost.annots = annots;
    }
    if marks_kept {
        lost.annots.clear();
    }
    lost
}

impl App {
    /// Is a navigation blocked by unsaved edits? Puts the confirm toast up and
    /// swallows the navigation; the next press decides.
    ///
    /// The discard answer is **the navigation itself, again**: the first press
    /// asks, the second goes. No letter can collide with a file operation that
    /// way — `d` used to be the discard, one key from the trash and, once the
    /// question expired under its own toast, the *same* key as the trash. The
    /// second press does not have to repeat the first exactly: whatever
    /// navigation it is, that is where the discard goes.
    ///
    /// **What is asked about is what would be lost.** A session is kept by
    /// the edit store — everything but its form answers is written to its
    /// entry on the way out and comes back with it — so a navigation away
    /// from one costs nothing and asks nothing. What is still worth the
    /// question: a PDF's form answers, which the store does not hold; a kept
    /// screenshot's marks when its `marks.json` could not be written; any
    /// session whose entry's last write failed; and a model, which has no
    /// entry. Answering throws that away and still keeps the rest
    /// (`discard_edits`).
    ///
    /// **A save of the session that is still running holds the navigation**
    /// rather than counting as saved: the save may yet fail, and the session
    /// is the only copy of the edits until it lands. The first press waits
    /// for it and goes when it lands (`App::settle_save`). A second press
    /// goes now and leaves the save running, but only when the save holds
    /// the session as it is; after later edits it asks like any departure.
    pub(super) fn guard_navigation(&mut self, offset: i32) -> bool {
        self.guard_departure(Leaving::Go(offset))
    }

    /// `guard_navigation` for any departure to another file: `true` when it
    /// is held or asked about, and does not happen now.
    pub(super) fn guard_departure(&mut self, leaving: Leaving) -> bool {
        // What the store keeps is what is decided on, so it is written now,
        // whatever the throttle says.
        self.store_write(None);
        match self.hold_navigation(&leaving) {
            Hold::Held => true,
            Hold::GoNow => false,
            Hold::Free => self.guard_leaving(leaving),
        }
    }

    /// The save half of `guard_departure` ([`on_press`]).
    fn hold_navigation(&mut self, leaving: &Leaving) -> Hold {
        let held = self.held_leave.take().is_some();
        let hold = on_press(Press {
            held,
            asked: self.question_live(),
            saving: self.saving_session(),
            covered: self.saving_as_is(),
            loses: self.edits_lost_by_leaving().is_some(),
        });
        match hold {
            Hold::Held => self.hold(leaving.clone()),
            // The save goes on by itself, and its notice says so.
            Hold::GoNow => self.saving_toast("Still saving".to_string()),
            // The hold's notice is not true any more. The leave guard puts
            // its question over this when it asks.
            Hold::Free if held => self.saving_toast("Still saving".to_string()),
            Hold::Free => {}
        }
        hold
    }

    /// Is the unsaved-edits question up and still answerable?
    fn question_live(&self) -> bool {
        self.nav_confirm
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() <= ui::toast::CONFIRM_LIFETIME)
    }

    /// Hold `leaving` until the session's save lands. Held, it does not
    /// expire the way the unsaved-edits question does.
    fn hold(&mut self, leaving: Leaving) {
        self.nav_confirm = None;
        self.held_leave = Some(leaving);
        self.hold_toast();
    }

    /// The notice for whatever is waiting on a save: the window, or a
    /// departure.
    pub(super) fn hold_toast(&mut self) {
        let message = if self.quit_after_save {
            QUIT_HELD
        } else {
            HELD
        };
        self.toasts.notify_sticky_with(
            message,
            false,
            &[("Cancel", ui::toast::ToastAction::Cancel, true)],
        );
    }

    /// A cleaning save of the session was just submitted. If it answers the
    /// unsaved-edits question (`s s`), what the question was about waits for
    /// it instead of expiring with the question: a departure is held, and a
    /// quit waits through `quit_after_save` and is checked again when the
    /// save lands (`App::finish_quit`). `true` when it did.
    pub(super) fn hold_asked(&mut self) -> bool {
        match self.nav_confirm.take() {
            Some((Leaving::Quit, _)) => {
                self.held_leave = None;
                self.quit_after_save = true;
                self.hold_toast();
                true
            }
            Some((leaving, _)) => {
                self.hold(leaving);
                true
            }
            None => false,
        }
    }

    /// `guard_navigation` for any way of leaving the file, closing the window
    /// among them.
    fn guard_leaving(&mut self, leaving: Leaving) -> bool {
        let Some(lost) = self.edits_lost_by_leaving() else {
            return false;
        };
        if let Some((_, asked_at)) = self.nav_confirm.take() {
            if asked_at.elapsed() <= ui::toast::CONFIRM_LIFETIME {
                // The second press: throw the edits away and let the caller
                // navigate wherever this press was going.
                self.discard_edits();
                return false;
            }
            // A stale question is no question — fall through and ask afresh.
        }
        let summary = lost.summary();
        self.nav_confirm = Some((leaving, Instant::now()));
        // The question and its toast expire together (`route` drops
        // `nav_confirm` at the same CONFIRM_LIFETIME the toast fades at), and
        // expiring unanswered is the Esc answer: stay, keep the edits.
        self.toasts.notify_confirm(
            format!("Unsaved {summary} — press again to discard, s s to save, Esc to stay"),
            &[
                ("Save", ui::toast::ToastAction::Save, false),
                ("Discard", ui::toast::ToastAction::Discard, true),
            ],
            false,
        );
        true
    }

    /// What leaving the file now would throw away, when anything: the
    /// session's unsaved edits, less what the store keeps. An entry or a
    /// screenshot's marks whose last write failed keep nothing until a write
    /// succeeds.
    pub(super) fn edits_lost_by_leaving(&self) -> Option<dlv_doc::edit::EditDoc> {
        let state = self.edit.as_ref().filter(|s| s.is_dirty())?;
        // Nothing is kept of a session holding what a save baked in.
        let kept = !state.baked && self.stored.as_ref().is_some_and(|l| l.keeps(&state.path));
        // A kept screenshot's marks are in its `marks.json`, not its entry.
        let marks_kept = match self.is_kept(&state.path) {
            true => self.marks_failed.is_none(),
            false => kept,
        };
        let lost = lost_on_leaving(&state.doc, kept, marks_kept);
        (!lost.is_clean()).then_some(lost)
    }

    /// Throw the edit session away, and the chrome that hangs off it. What
    /// the store keeps of the session is not thrown away with it: the entry
    /// is written as the session leaves, as on any navigation, and what goes
    /// is what the store does not hold (`guard_navigation`).
    fn discard_edits(&mut self) {
        self.store_close();
        self.edit = None;
        self.preview_bake = None;
        self.close_grade();
        self.toasts.clear();
    }

    /// Throw the edits away and go where the navigation was going — the
    /// toast's Discard button, which still knows the offset the question was
    /// asked about.
    pub(super) fn discard_and_navigate(&mut self) {
        let Some((leaving, _)) = self.nav_confirm.take() else {
            return;
        };
        self.discard_edits();
        self.proceed(leaving);
    }

    /// Go where a held-up departure was going.
    pub(super) fn proceed(&mut self, leaving: Leaving) {
        match leaving {
            Leaving::Go(offset) => self.proceed_navigation(offset, Instant::now()),
            Leaving::Open(path) => self.open_path(path, Instant::now()),
            Leaving::Quit => self.quit = true,
        }
    }

    /// Close the window, unless that would lose something: `q`, `Esc` on a
    /// plain view, the swipe down, the title bar's × and the compositor's
    /// close all come here. A running save is waited for, and unsaved edits
    /// are asked about; asking again goes ahead.
    pub(super) fn request_quit(&mut self) {
        // A note still being typed is an edit like any other.
        if let Some(state) = &mut self.edit {
            annotate::commit_text(state);
        }
        // What the store keeps is what is decided on (`guard_departure`).
        self.store_write(None);
        if self.hold_for_saves() || self.guard_leaving(Leaving::Quit) {
            return;
        }
        self.quit = true;
    }

    /// Is a save (or a print) still running? Closing then waits for it, and
    /// closing again stops it: nothing is left half-written either way, since
    /// the window goes only once the worker has answered.
    pub(super) fn hold_for_saves(&mut self) -> bool {
        let Some(saver) = self.saver.as_mut().filter(|s| s.is_busy()) else {
            return false;
        };
        // Closing outranks a navigation that was waiting on the same save.
        self.held_leave = None;
        if self.quit_after_save {
            saver.cancel_all();
        } else {
            self.quit_after_save = true;
            self.hold_toast();
        }
        true
    }

    /// The end of a job the window was waiting to close behind.
    pub(super) fn finish_quit(&mut self, done: &crate::export::Done) {
        if !self.quit_after_save || self.saver.as_ref().is_some_and(Saver::is_busy) {
            return;
        }
        self.quit_after_save = false;
        match done {
            // Its toast says what went wrong, in a window that is still there.
            crate::export::Done::Failed(_) | crate::export::Done::PrintFailed(_) => {}
            crate::export::Done::Canceled { .. } | crate::export::Done::PrintCanceled { .. } => {
                self.quit = true
            }
            // Edits made since the save, or never part of it (a print), are
            // still asked about.
            _ => self.request_quit(),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::path::Path;

    use dlv_doc::Orientation;

    use crate::edit::EditState;

    /// Leaving a session the store keeps loses nothing but its form answers:
    /// its marks, grade, finish, crop, turn, straighten and trim go to the
    /// entry. A kept screenshot's marks are kept only while its `marks.json`
    /// is written. Leaving a session nothing keeps loses everything unsaved.
    #[test]
    fn leaving_a_kept_session_loses_only_its_form_answers() {
        use dlv_doc::edit::{AnnotOp, EditDoc, FillValue, Point};
        let mut graded = EditDoc::default();
        graded.grade.exposure = 0.8;
        graded.finish.vignette = -0.3;
        graded.crop = Some(dlv_doc::edit::Rect::from_size(10.0, 10.0));
        graded.orient = Orientation::Rotate90;
        graded.straighten = 1.5;
        graded.trim = Some((0, 1_000_000));
        graded.cuts.push((100, 200));
        graded.gain_db = 2.0;
        let mut state = EditState::new(Path::new("/pics/a.jpg"), crate::edit::Media::Still);
        state.push(AnnotOp::Arrow {
            from: Point::new(1.0, 1.0),
            to: Point::new(50.0, 40.0),
            style: dlv_doc::edit::Style::default(),
        });
        graded.annots = state.doc.annots.clone();
        assert!(
            lost_on_leaving(&graded, true, true).is_clean(),
            "the store keeps all of that"
        );
        assert_eq!(
            lost_on_leaving(&graded, false, false),
            graded,
            "nothing keeps it"
        );

        // A screenshot whose marks could not be written: the marks are lost,
        // and nothing else.
        let lost = lost_on_leaving(&graded, true, false);
        assert_eq!(lost.annots, graded.annots, "the annotations are lost");
        assert!(
            lost.grade.is_identity() && lost.crop.is_none() && lost.trim.is_none(),
            "and nothing else"
        );
        assert_eq!(lost.summary(), "1 annotation");

        // A form answer is never the store's.
        let mut answered = graded.clone();
        answered.set_fill(0, 2, FillValue::Text("123-45-6789".to_string()));
        let lost = lost_on_leaving(&answered, true, true);
        assert_eq!(lost.fills, answered.fills);
        assert_eq!(
            lost.summary(),
            "1 field",
            "which is what the question names"
        );
    }

    /// A departure while a save of the session runs waits for it. Pressed
    /// again, it goes now only when the save holds the session as it is;
    /// after later edits the leave guard asks. A press that answers the
    /// question goes to the guard, which discards.
    #[test]
    fn a_second_press_goes_now_only_when_the_save_holds_the_session() {
        let saving = Press {
            saving: true,
            loses: true,
            ..Press::default()
        };
        assert_eq!(on_press(saving), Hold::Held, "the first press waits");
        assert_eq!(
            on_press(Press {
                held: true,
                covered: true,
                ..saving
            }),
            Hold::GoNow,
            "nothing since the save: it goes"
        );
        assert_eq!(
            on_press(Press {
                held: true,
                covered: false,
                ..saving
            }),
            Hold::Free,
            "edited since the save: the guard asks"
        );
        assert_eq!(
            on_press(Press {
                asked: true,
                ..saving
            }),
            Hold::Free,
            "the press after the question is its answer"
        );
        assert_eq!(
            on_press(Press {
                loses: false,
                ..saving
            }),
            Hold::Free,
            "nothing to lose: no wait"
        );
        assert_eq!(on_press(Press::default()), Hold::Free, "no save");
    }

    /// A held departure goes when the last cleaning save of the session
    /// lands. A save that does not clean the session never moves it; a
    /// cleaning save that fails drops it.
    #[test]
    fn a_held_departure_waits_for_the_last_cleaning_save() {
        assert_eq!(
            after_save(true, false, false),
            AfterSave::Keep,
            "a frame export landed"
        );
        assert_eq!(
            after_save(false, false, false),
            AfterSave::Keep,
            "a frame export failed"
        );
        assert_eq!(
            after_save(false, true, true),
            AfterSave::Drop,
            "a save failed"
        );
        assert_eq!(after_save(false, true, false), AfterSave::Drop);
        // Two saves of the session in flight.
        assert_eq!(
            after_save(true, true, true),
            AfterSave::Keep,
            "the first landed"
        );
        assert_eq!(
            after_save(true, true, false),
            AfterSave::Go,
            "the second landed"
        );
    }
}
