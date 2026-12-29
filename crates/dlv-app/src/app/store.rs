//! Edit-store persistence: the session's link to its entry in the edit store,
//! and the `App` methods that read, write and close that entry and the marks
//! kept with a screenshot.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::App;

/// The edit session's entry in the edit store (`dlv_doc::store`): which
/// picture it is, by content, and what the store holds for it now.
///
/// Only a still's session has one, and only one opened for edit mode — a
/// session opened for a save in preview mode shows the file and restores
/// nothing, so it has nothing to write back either.
pub(super) struct StoreLink {
    pub(super) path: PathBuf,
    pub(super) fingerprint: dlv_doc::store::Fingerprint,
    /// What the entry held when the session opened.
    pub(super) base: Option<dlv_doc::store::StoredEdit>,
    /// What the entry holds now. `None` is no entry.
    on_disk: Option<dlv_doc::store::StoredEdit>,
    /// When it was last written, for the once-a-second limit.
    written_at: Option<Instant>,
    /// The front end the session's grade goes through: the developed RAW,
    /// or the picture's own pixels — the preview, for a RAW that could not
    /// be developed. Written into the entry with the edit.
    source: dlv_doc::store::SourceKind,
    /// The display-oriented size of the picture the session crops, written
    /// into the entry with the edit. `None` while it is not known — after an
    /// overwrite, until the new file has been decoded.
    size: Option<(u32, u32)>,
    /// The session's settings as a restore that could not put all of the
    /// entry back left them (`StoredEdit::apply_for`). Until the session
    /// moves away from them the entry is not written — what was left out of
    /// the session is still the entry's, for the picture it was made on.
    held: Option<dlv_doc::store::StoredEdit>,
    /// The last write failed, so the entry does not hold the session. Until
    /// a write succeeds, leaving the session loses what the entry would
    /// have kept, and asks (`App::edits_lost_by_leaving`).
    unwritten: bool,
}

impl StoreLink {
    /// Does the entry hold the session on `path`? Not while its last write
    /// failed.
    pub(super) fn keeps(&self, path: &Path) -> bool {
        self.path == path && !self.unwritten
    }

    /// Record how a write of `want` went. A failure that starts a run of
    /// failures comes back as the message for the one toast that run gets.
    fn wrote(
        &mut self,
        want: Option<dlv_doc::store::StoredEdit>,
        result: Result<(), String>,
    ) -> Option<String> {
        match result {
            Ok(()) => {
                self.on_disk = want;
                self.unwritten = false;
                None
            }
            Err(e) => {
                log::warn!("edit store: {e}");
                let first = !self.unwritten;
                self.unwritten = true;
                first.then_some(e)
            }
        }
    }

    /// What the entry should hold for a session whose settings are
    /// `settings`, when that is not what it holds now — `Some(None)` being no
    /// entry at all. `None` when the entry is already right, or is `held`: a
    /// restore put only part of it back and the session has changed nothing
    /// since, so what was left out is still the entry's. The first change
    /// lets go of it, and from then on the session is the entry.
    fn behind(
        &mut self,
        settings: dlv_doc::store::StoredEdit,
    ) -> Option<Option<dlv_doc::store::StoredEdit>> {
        if self.held == Some(settings) {
            return None;
        }
        self.held = None;
        let want = (!settings.is_neutral()).then(|| settings.on(self.source, self.size));
        // What the entry was made on is written with every change, and is no
        // change on its own: an entry from before it was recorded is not
        // rewritten just for being opened.
        let bare =
            |e: Option<dlv_doc::store::StoredEdit>| e.map(dlv_doc::store::StoredEdit::settings);
        (bare(want) != bare(self.on_disk)).then_some(want)
    }
}

/// How often a session's entry is rewritten while it is being edited, at
/// most. Leaving the session, the file or the app writes it at once.
const STORE_EVERY: Duration = Duration::from_millis(1000);

impl App {
    /// Tie the session on screen to its entry in the edit store, and restore
    /// the entry into it: as the document the session starts from, not as a
    /// step that can be undone. A still's edit-mode session only, once; a
    /// session that already holds edits keeps them and writes them back.
    ///
    /// The entry goes back only as far as it still means the same thing on
    /// the picture in hand (`StoredEdit::apply_for`): a grade made on the
    /// developed RAW is not put on its camera preview (or the other way
    /// round), nor a crop on a picture of another size. An entry put back in
    /// part is not written over until the session itself changes something
    /// (`StoreLink::held`).
    ///
    /// The fingerprint reads up to 160 KiB of the file, which is why it is
    /// taken here, once, as the session opens, and not on every write.
    pub(super) fn link_store(&mut self) {
        let Some(state) = &self.edit else { return };
        if state.media != crate::edit::Media::Still {
            return;
        }
        if self.stored.as_ref().is_some_and(|l| l.path == state.path) {
            return;
        }
        // A link left from another file has already been written out where
        // that file was left; it goes now.
        self.stored = None;
        let path = state.path.clone();
        let Some((source, size)) = self.store_source(&path) else {
            return;
        };
        let Ok(fingerprint) = dlv_doc::store::Fingerprint::of(&path) else {
            return;
        };
        let Some(store) = dlv_doc::store::Store::user() else {
            return;
        };
        let entry = store.load_fp(fingerprint);
        let marks = match self.is_kept(&path) {
            true => dlv_doc::kept::load_marks(&path),
            false => Vec::new(),
        };
        let mut restored = false;
        let mut withheld = dlv_doc::store::Withheld::default();
        let mut held = None;
        if let (Some(entry), Some(state)) = (&entry, &mut self.edit) {
            let fresh = !state.history.can_undo() && !state.history.can_redo();
            if fresh && state.doc == dlv_doc::edit::EditDoc::default() {
                withheld = entry.apply_for(&mut state.doc, source, size);
                restored = state.doc != dlv_doc::edit::EditDoc::default();
                if withheld.any() {
                    held = Some(dlv_doc::store::StoredEdit::from_doc(&state.doc));
                }
            }
        }
        if let Some(state) = self.edit.as_mut().filter(|_| !marks.is_empty()) {
            let fresh = !state.history.can_undo() && !state.history.can_redo();
            if fresh && state.doc.annots.is_empty() {
                state.doc.annots = marks.clone();
                self.marks_on_disk = marks;
                restored = true;
            }
        }
        self.stored = Some(StoreLink {
            path,
            fingerprint,
            base: entry,
            on_disk: entry,
            written_at: None,
            source,
            size: Some(size),
            held,
            unwritten: false,
        });
        if restored {
            // The preview bake and the graded texture were of the file.
            self.preview_bake = None;
        }
        match entry.and_then(|e| e.source).filter(|_| withheld.look) {
            Some(made_on) => self
                .toasts
                .notify(made_on.withheld_note().to_string(), false),
            None if restored => self.toasts.notify("Edits restored".to_string(), false),
            None => {}
        }
    }

    /// The front end the still at `path` is graded through and its
    /// display-oriented size, as the library holds it now: what an entry is
    /// checked against and written with.
    fn store_source(&self, path: &Path) -> Option<(dlv_doc::store::SourceKind, (u32, u32))> {
        let frame = self.library.still(path)?;
        let source = match frame.raw {
            Some(_) => dlv_doc::store::SourceKind::Raw,
            None => dlv_doc::store::SourceKind::Srgb,
        };
        Some((
            source,
            frame.orientation.apply_to_size(frame.width, frame.height),
        ))
    }

    /// The settings the session's entry would hold now, when it has one.
    fn store_settings(&self) -> Option<dlv_doc::store::StoredEdit> {
        let link = self.stored.as_ref()?;
        let state = self.edit.as_ref().filter(|s| s.path == link.path)?;
        Some(dlv_doc::store::StoredEdit::from_doc(&state.doc))
    }

    /// Write the entry if it is behind the document. `now` is `None` for the
    /// writes that cannot wait (leaving the session, the file, the app);
    /// otherwise a write waits for the pointer to come up and for a second
    /// since the last one, and asks for the frame that will make it.
    pub(super) fn store_write(&mut self, now: Option<(Instant, bool, &egui::Context)>) {
        if !now.is_some_and(|(_, pointer_down, _)| pointer_down) {
            self.write_marks(now.map(|(now, _, ctx)| (now, ctx)));
        }
        let Some(settings) = self.store_settings() else {
            return;
        };
        // A file just written over is decoded again before its size is
        // known; until then only a write that cannot wait goes ahead.
        if self.stored.as_ref().is_some_and(|l| l.size.is_none()) {
            let size = self
                .stored
                .as_ref()
                .and_then(|l| self.store_source(&l.path))
                .map(|(_, size)| size);
            if let Some(link) = &mut self.stored {
                link.size = size;
            }
        }
        let Some(link) = &mut self.stored else { return };
        if link.size.is_none() && now.is_some() {
            return;
        }
        let Some(want) = link.behind(settings) else {
            // The entry already holds what the session would write.
            link.unwritten = false;
            return;
        };
        if let Some((now, pointer_down, ctx)) = now {
            if pointer_down {
                return;
            }
            if let Some(at) = link.written_at {
                let since = now.saturating_duration_since(at);
                if since < STORE_EVERY {
                    ctx.request_repaint_after(STORE_EVERY - since);
                    return;
                }
            }
        }
        let Some(store) = dlv_doc::store::Store::user() else {
            return;
        };
        let written = match &want {
            Some(edit) => store.save_fp(link.fingerprint, &link.path, edit),
            None => store.remove_fp(link.fingerprint),
        };
        let failed = link.wrote(want, written.map_err(|e| e.to_string()));
        // A failed write is retried on the same once-a-second limit.
        link.written_at = Some(Instant::now());
        if let Some(e) = failed {
            self.toasts
                .notify(format!("Couldn't keep these edits: {e}"), true);
        }
    }

    /// Is `path` a screenshot that is kept, with its marks, whether it is
    /// saved or not (`dlv_doc::kept`)?
    pub(super) fn is_kept(&self, path: &Path) -> bool {
        self.screenshot
            .as_ref()
            .is_some_and(|(kept, _)| kept == path)
    }

    /// Write a kept screenshot's annotations beside it, if they have changed.
    /// `now` is `None` for a write that cannot wait; otherwise a failed write
    /// is retried at most once a second. While they are not on disk, leaving
    /// counts them as lost (`App::edits_lost_by_leaving`).
    fn write_marks(&mut self, now: Option<(Instant, &egui::Context)>) {
        let Some(state) = self.edit.as_ref().filter(|s| self.is_kept(&s.path)) else {
            return;
        };
        if state.doc.annots == self.marks_on_disk {
            self.marks_failed = None;
            return;
        }
        if let (Some((now, ctx)), Some(at)) = (now, self.marks_failed) {
            let since = now.saturating_duration_since(at);
            if since < STORE_EVERY {
                ctx.request_repaint_after(STORE_EVERY - since);
                return;
            }
        }
        match dlv_doc::kept::save_marks(&state.path, &state.doc.annots) {
            Ok(()) => {
                self.marks_on_disk = state.doc.annots.clone();
                self.marks_failed = None;
            }
            Err(e) => {
                log::warn!("keeping the annotations: {e}");
                // One toast per run of failures.
                if self.marks_failed.is_none() {
                    self.toasts
                        .notify(format!("Couldn't keep these edits: {e}"), true);
                }
                self.marks_failed = Some(Instant::now());
            }
        }
    }

    /// Write the entry out now and let the session's link go.
    pub(super) fn store_close(&mut self) {
        self.store_write(None);
        self.stored = None;
    }

    /// A save wrote over the picture itself: its edits are in its pixels now,
    /// and an entry that put them on again would be the grade twice. The
    /// entry its old bytes had goes — `was`, taken when the save was asked
    /// for, which is still known when the session has since moved on to
    /// another file — and a session still on it is tied to the new file's
    /// content. A link to any other file is not touched.
    pub(super) fn store_overwritten(
        &mut self,
        dest: &Path,
        was: Option<dlv_doc::store::Fingerprint>,
    ) {
        let linked = self.stored.as_ref().filter(|l| l.path == dest);
        let old: Vec<dlv_doc::store::Fingerprint> = linked
            .map(|l| l.fingerprint)
            .into_iter()
            .chain(was)
            .collect();
        if let Some(store) = dlv_doc::store::Store::user() {
            for (i, fp) in old.iter().enumerate() {
                if old[..i].contains(fp) {
                    continue;
                }
                if let Err(e) = store.remove_fp(*fp) {
                    log::warn!("edit store: {e}");
                }
            }
        }
        let Some(link) = self.stored.as_mut().filter(|l| l.path == dest) else {
            return;
        };
        match dlv_doc::store::Fingerprint::of(dest) {
            Ok(fingerprint) => {
                link.fingerprint = fingerprint;
                link.base = None;
                link.on_disk = None;
                link.held = None;
                // The new file is the size the save made it, which is known
                // once it has been decoded again (`store_write`).
                link.size = None;
                link.written_at = None;
            }
            Err(_) => self.stored = None,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use dlv_doc::Orientation;

    /// An entry put back only in part is not written over until the session
    /// changes something — and then the session is the entry, made on what
    /// the session is made on. An entry from before the source and the size
    /// were recorded is not rewritten for being opened, and settings back at
    /// neutral are no entry.
    #[test]
    fn a_partly_restored_entry_is_kept_until_the_session_changes_it() {
        use dlv_doc::store::{SourceKind, StoredEdit};
        let mut on_raw = StoredEdit::default();
        on_raw.grade.exposure = 1.2;
        on_raw.orient = Orientation::Rotate90;
        let on_raw = on_raw.on(SourceKind::Raw, Some((5202, 3465)));
        // Opened on the preview: only the turn went back.
        let mut doc = dlv_doc::edit::EditDoc::default();
        let withheld = on_raw.apply_for(&mut doc, SourceKind::Srgb, (5184, 3456));
        assert!(withheld.look);
        let restored = StoredEdit::from_doc(&doc);
        let mut link = StoreLink {
            path: PathBuf::from("/pics/IMG_1.CR2"),
            fingerprint: dlv_doc::store::Fingerprint(7),
            base: Some(on_raw),
            on_disk: Some(on_raw),
            written_at: None,
            source: SourceKind::Srgb,
            size: Some((5184, 3456)),
            held: Some(restored),
            unwritten: false,
        };
        assert_eq!(link.behind(restored), None, "left alone, frame after frame");
        assert_eq!(link.behind(restored), None);
        // A change: the session's settings, made on the preview.
        let mut changed = restored;
        changed.grade.contrast = 1.2;
        let want = link.behind(changed).expect("written");
        assert_eq!(want, Some(changed.on(SourceKind::Srgb, Some((5184, 3456)))));
        assert_eq!(link.held, None, "let go of");
        link.on_disk = want;
        // Changed back, it is written back: the hold does not return.
        assert!(link.behind(restored).is_some());

        // An entry with no source or size, put back whole: no write.
        let mut old = StoredEdit::default();
        old.grade.exposure = 0.5;
        let mut link = StoreLink {
            on_disk: Some(old),
            base: Some(old),
            held: None,
            ..link
        };
        assert_eq!(link.behind(old), None);
        // Back to neutral: no entry.
        assert_eq!(link.behind(StoredEdit::default()), Some(None));
    }

    /// A failed write leaves the entry behind the session: it is said once
    /// per run of failures, and until a write succeeds, leaving the session
    /// loses its grade and crop like any other unsaved edit.
    #[test]
    fn an_unwritten_entry_keeps_nothing() {
        use dlv_doc::store::{SourceKind, StoredEdit};
        let path = PathBuf::from("/pics/a.jpg");
        let mut link = StoreLink {
            path: path.clone(),
            fingerprint: dlv_doc::store::Fingerprint(7),
            base: None,
            on_disk: None,
            written_at: None,
            source: SourceKind::Srgb,
            size: Some((4000, 3000)),
            held: None,
            unwritten: false,
        };
        let mut graded = dlv_doc::edit::EditDoc::default();
        graded.grade.exposure = 0.8;
        graded.crop = Some(dlv_doc::edit::Rect::from_size(10.0, 10.0));
        let want = Some(StoredEdit::from_doc(&graded));
        let lost =
            |link: &StoreLink| super::super::leaving::lost_on_leaving(&graded, link.keeps(&path));

        assert!(link.keeps(&path) && lost(&link).is_clean(), "written: kept");
        assert_eq!(
            link.wrote(want, Err("disk full".into())),
            Some("disk full".to_string()),
            "the first failure is said"
        );
        assert_eq!(link.on_disk, None, "nothing is on disk");
        assert!(!link.keeps(&path));
        let gone = lost(&link);
        assert_eq!(gone.grade, graded.grade, "the grade is lost");
        assert_eq!(gone.crop, graded.crop, "and the crop");
        assert_eq!(
            link.wrote(want, Err("disk full".into())),
            None,
            "the same run is not said again"
        );
        assert_eq!(link.wrote(want, Ok(())), None);
        assert_eq!(link.on_disk, want);
        assert!(lost(&link).is_clean(), "written again: kept");
        assert!(!link.keeps(Path::new("/pics/b.jpg")), "another file's");
    }
}
