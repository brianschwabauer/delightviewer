//! The leave guards: what a navigation or a quit does when it would lose
//! unsaved edits or cut off a save still being written.

use std::time::Instant;

use crate::edit::annotate;
use crate::export::Saver;
use crate::ui;

use super::App;

/// Where a departure held up by unsaved edits was going.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Leaving {
    /// To another file, by `App::proceed_navigation`'s offset.
    Go(i32),
    /// Out: the window closes.
    Quit,
}

/// What a navigation press does while a save of the session is running.
enum Hold {
    /// It waits for the save.
    Held,
    /// It goes now, without asking, and the save keeps running.
    GoNow,
    /// No save of the session is running: the ordinary leave guard decides.
    Free,
}

/// The notice for a navigation waiting on a save.
const HELD: &str = "Still saving — moves on when it's done · press again to go now";

/// What of `doc` is lost when its session is left: all of it, or — when the
/// edit store keeps the session (`kept`) — only what an entry does not hold.
pub(super) fn lost_on_leaving(doc: &dlv_doc::edit::EditDoc, kept: bool) -> dlv_doc::edit::EditDoc {
    let mut lost = doc.clone();
    if kept {
        dlv_doc::store::StoredEdit::default().apply_to(&mut lost);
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
    /// **What is asked about is what would be lost.** A still's session is
    /// kept by the edit store — its grade, finish, crop, turn and straighten
    /// are written to its entry on the way out and come back with it — so a
    /// navigation away from one costs nothing and asks nothing, and only its
    /// annotations, which the store does not hold, are worth the question.
    /// Answering it throws those away and still keeps the rest
    /// (`discard_edits`). Everything the store does not keep — a clip, a
    /// page, a drawing, a model — is asked about whole, as it always was.
    ///
    /// **A save of the session that is still running holds the navigation**
    /// rather than counting as saved: the save may yet fail, and the session
    /// is the only copy of the edits until it lands. The first press waits
    /// for it and goes when it lands (`App::settle_save`); a second press
    /// goes now and leaves the save running.
    pub(super) fn guard_navigation(&mut self, offset: i32) -> bool {
        match self.hold_navigation(offset) {
            Hold::Held => true,
            Hold::GoNow => false,
            Hold::Free => self.guard_leaving(Leaving::Go(offset)),
        }
    }

    /// The save half of `guard_navigation`: hold a navigation behind a
    /// running save of the session, when leaving now would lose something.
    fn hold_navigation(&mut self, offset: i32) -> Hold {
        if self.held_leave.take().is_some() {
            // The second press: go, and let the save finish on its own.
            self.saving_toast("Still saving".to_string());
            return Hold::GoNow;
        }
        if !self.saving_session() || self.edits_lost_by_leaving().is_none() {
            return Hold::Free;
        }
        self.hold(Leaving::Go(offset));
        Hold::Held
    }

    /// Hold `leaving` until the session's save lands. Held, it does not
    /// expire the way the unsaved-edits question does.
    fn hold(&mut self, leaving: Leaving) {
        self.nav_confirm = None;
        self.held_leave = Some(leaving);
        self.toasts.notify_sticky_with(
            HELD,
            false,
            &[("Cancel", ui::toast::ToastAction::Cancel, true)],
        );
    }

    /// A save of the session was just submitted. If it answers the
    /// unsaved-edits question a navigation asked (`s s`), that navigation
    /// is held until the save lands instead of expiring with the question.
    /// `true` when it was.
    pub(super) fn hold_asked_navigation(&mut self) -> bool {
        match self.nav_confirm {
            Some((leaving @ Leaving::Go(_), _)) => {
                self.hold(leaving);
                true
            }
            _ => false,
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
    /// session's unsaved edits, less what the store keeps of a still's.
    /// An entry or a screenshot's marks whose last write failed keep
    /// nothing until a write succeeds.
    pub(super) fn edits_lost_by_leaving(&self) -> Option<dlv_doc::edit::EditDoc> {
        let state = self.edit.as_ref().filter(|s| s.is_dirty())?;
        let kept = self.stored.as_ref().is_some_and(|l| l.keeps(&state.path));
        let mut lost = lost_on_leaving(&state.doc, kept);
        if self.is_kept(&state.path) && self.marks_failed.is_none() {
            lost.annots.clear();
        }
        (!lost.is_clean()).then_some(lost)
    }

    /// Throw the edit session away, and the chrome that hangs off it. What
    /// the store keeps of a still's session is not thrown away with it: the
    /// entry is written as the session leaves, as on any navigation, and
    /// what goes is what the store does not hold — the annotations
    /// (`guard_navigation`).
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
            self.toasts.notify_sticky_with(
                "Still saving — closes when it's done",
                false,
                &[("Cancel", ui::toast::ToastAction::Cancel, true)],
            );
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

    /// Leaving a still the store keeps loses nothing but its annotations:
    /// its grade, finish, crop, turn and straighten go to the entry. Leaving
    /// anything the store does not keep loses everything unsaved.
    #[test]
    fn leaving_a_kept_still_loses_only_its_annotations() {
        use dlv_doc::edit::{AnnotOp, EditDoc, Point};
        let mut graded = EditDoc::default();
        graded.grade.exposure = 0.8;
        graded.finish.vignette = -0.3;
        graded.crop = Some(dlv_doc::edit::Rect::from_size(10.0, 10.0));
        graded.orient = Orientation::Rotate90;
        graded.straighten = 1.5;
        assert!(
            lost_on_leaving(&graded, true).is_clean(),
            "the store keeps all of that"
        );
        assert_eq!(lost_on_leaving(&graded, false), graded, "nothing keeps it");

        let mut marked = graded.clone();
        let mut state = EditState::new(Path::new("/pics/a.jpg"), crate::edit::Media::Still);
        state.push(AnnotOp::Arrow {
            from: Point::new(1.0, 1.0),
            to: Point::new(50.0, 40.0),
            style: dlv_doc::edit::Style::default(),
        });
        marked.annots = state.doc.annots.clone();
        let lost = lost_on_leaving(&marked, true);
        assert_eq!(lost.annots, marked.annots, "the annotations are lost");
        assert!(
            lost.grade.is_identity() && lost.crop.is_none(),
            "and nothing else"
        );
        assert_eq!(
            lost.summary(),
            "1 annotation",
            "which is what the question names"
        );
    }
}
