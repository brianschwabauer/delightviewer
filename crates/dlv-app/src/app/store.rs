//! Edit-store persistence: the session's link to its entry in the edit store,
//! and the `App` methods that read, write and close that entry and the marks
//! kept with a screenshot.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use dlv_doc::edit::EditDoc;
use dlv_doc::store::{Fingerprint, SourceKind, Store, StoredEdit, Withheld};

use super::App;

/// The edit session's entry in the edit store (`dlv_doc::store`): which
/// file it is, by content, and what the store holds for it now.
///
/// Every kind with an edit session has one but a model, whose marks sit
/// over a camera the file does not hold, and only a session opened for edit
/// mode: a session opened for a save in preview mode shows the file and
/// restores nothing, so it has nothing to write back either.
pub(super) struct StoreLink {
    pub(super) path: PathBuf,
    pub(super) fingerprint: Fingerprint,
    /// What the entry held when the session opened.
    pub(super) base: Option<StoredEdit>,
    /// What the entry holds now. `None` is no entry.
    on_disk: Option<StoredEdit>,
    /// When it was last written, for the once-a-second limit.
    written_at: Option<Instant>,
    /// A still's front end: the developed RAW, or the picture's own pixels
    /// (the preview, for a RAW that could not be developed). Written into
    /// the entry with the edit. `None` for every other kind, whose entry the
    /// fingerprint alone ties to the same content.
    source: Option<SourceKind>,
    /// The display-oriented size of the still the session crops, written
    /// into the entry with the edit. `None` while it is not known (after an
    /// overwrite, until the new file has been decoded) and for every other
    /// kind.
    size: Option<(u32, u32)>,
    /// Does the entry hold the annotations? Not a kept screenshot's: those
    /// are kept beside it, in its `marks.json` (`dlv_doc::kept`).
    annots: bool,
    /// The session's edit as a restore that could not put all of the entry
    /// back left it (`StoredEdit::apply_for`), or as a session that already
    /// held edits had it when it was linked. Until the session moves away
    /// from it the entry is not written: what the session lacks is still the
    /// entry's.
    held: Option<StoredEdit>,
    /// The last write failed, so the entry does not hold the session. Until
    /// a write succeeds, leaving the session loses what the entry would
    /// have kept, and asks (`App::edits_lost_by_leaving`).
    unwritten: bool,
    /// The file changed on disk under the session (`App::check_file` saw
    /// it). The entry is of bytes no file holds any more, so it keeps
    /// nothing, and leaving asks.
    pub(super) stale: bool,
}

/// What an entry for `doc` holds, with or without its annotations.
fn entry_of(doc: &EditDoc, annots: bool) -> StoredEdit {
    let mut edit = StoredEdit::from_doc(doc);
    if !annots {
        edit.annots = Vec::new();
    }
    edit
}

impl StoreLink {
    /// Does the entry hold the session on `path`? Not while its last write
    /// failed.
    pub(super) fn keeps(&self, path: &Path) -> bool {
        self.path == path && !self.unwritten && !self.stale
    }

    /// Record how a write of `want` went. A failure that starts a run of
    /// failures comes back as the message for the one toast that run gets.
    fn wrote(&mut self, want: Option<StoredEdit>, result: Result<(), String>) -> Option<String> {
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

    /// Is the entry behind a session whose document is `doc`? Not when it
    /// already holds what the session would write, and not while it is
    /// `held`: the session has changed nothing since it was linked, so what
    /// it lacks is still the entry's. The first change lets go of the hold,
    /// and from then on the session is the entry.
    ///
    /// Asked every frame, so it compares field by field and allocates
    /// nothing.
    fn behind(&mut self, doc: &EditDoc) -> bool {
        if self
            .held
            .as_ref()
            .is_some_and(|h| h.holds(doc, self.annots))
        {
            return false;
        }
        self.held = None;
        // What the entry was made on is written with every change, and is no
        // change on its own: an entry from before it was recorded is not
        // rewritten just for being opened.
        match &self.on_disk {
            Some(entry) => entry.is_neutral() || !entry.holds(doc, self.annots),
            None => !StoredEdit::default().holds(doc, self.annots),
        }
    }

    /// What the entry should hold for a session whose document is `doc`:
    /// `None` for no entry at all.
    fn want(&self, doc: &EditDoc) -> Option<StoredEdit> {
        let edit = entry_of(doc, self.annots);
        if edit.is_neutral() {
            return None;
        }
        Some(match self.source {
            Some(source) => edit.on(source, self.size),
            None => edit,
        })
    }
}

/// How often a session's entry is rewritten while it is being edited, at
/// most. Leaving the session, the file or the app writes it at once.
const STORE_EVERY: Duration = Duration::from_millis(1000);

impl App {
    /// The edit store. A test has its own (`store_at`) or none, so no test
    /// writes to the real one.
    pub(super) fn edit_store(&self) -> Option<Store> {
        #[cfg(test)]
        return self.store_at.clone();
        #[cfg(not(test))]
        Store::user()
    }

    /// Tie the session on screen to its entry in the edit store, and restore
    /// the entry into it: as the document the session starts from, not as a
    /// step that can be undone. An edit-mode session only, once, and before
    /// whatever opened the session acts on it; a session that already holds
    /// edits keeps them and writes them back once it changes them.
    ///
    /// A still's entry goes back only as far as it still means the same
    /// thing on the picture in hand (`StoredEdit::apply_for`): a grade made
    /// on the developed RAW is not put on its camera preview (or the other
    /// way round), nor a crop or annotations on a picture of another size.
    /// Every other kind gets all of it back: the fingerprint already says the
    /// content is the same. An entry put back in part is not written over
    /// until the session itself changes something (`StoreLink::held`).
    ///
    /// The fingerprint reads up to 160 KiB of the file, which is why it is
    /// taken here, once, as the session opens, and not on every write.
    pub(super) fn link_store(&mut self) {
        let Some(state) = &self.edit else { return };
        // A model's marks are over a camera the file does not hold.
        if state.media == crate::edit::Media::Model {
            return;
        }
        if self.stored.as_ref().is_some_and(|l| l.path == state.path) {
            return;
        }
        // A link left from another file has already been written out where
        // that file was left; it goes now.
        self.stored = None;
        let path = state.path.clone();
        let still = match state.media {
            crate::edit::Media::Still => match self.store_source(&path) {
                Some(found) => Some(found),
                None => return,
            },
            _ => None,
        };
        let Some(store) = self.edit_store() else {
            return;
        };
        // The file has changed since the picture on screen was read: its
        // fingerprint is of bytes the session is not of. The reload goes
        // first, and the session after it is tied to the new bytes.
        if self
            .library
            .baseline(&path)
            .is_some_and(|b| b != crate::state::file_stamp(&path))
        {
            return;
        }
        let Ok(fingerprint) = Fingerprint::of(&path) else {
            return;
        };
        let entry = store.load_fp(fingerprint);
        let shot = self.is_kept(&path);
        let marks = match shot {
            true => dlv_doc::kept::load_marks(&path),
            false => Vec::new(),
        };
        let mut restored = false;
        let mut withheld = Withheld::default();
        let mut held = None;
        if let (Some(entry), Some(state)) = (&entry, &mut self.edit) {
            // Nothing an entry holds has been touched yet, at any step undo
            // or redo can reach: a session that only answered a form.
            let neutral = StoredEdit::default();
            let untouched = neutral.holds(&state.doc, !shot)
                && state.history.snapshots().all(|d| neutral.holds(d, !shot));
            if untouched {
                // The entry goes into every step too, so it is the floor of
                // the history: undo takes back the answers, never the entry.
                let put = |doc: &mut EditDoc| match still {
                    Some((source, size)) => {
                        // A screenshot's marks come from beside it, below.
                        let marks = shot.then(|| std::mem::take(&mut doc.annots));
                        let withheld = entry.apply_for(doc, source, size);
                        if let Some(marks) = marks {
                            doc.annots = marks;
                        }
                        withheld
                    }
                    None => {
                        entry.apply_to(doc);
                        Withheld::default()
                    }
                };
                withheld = put(&mut state.doc);
                for doc in state.history.snapshots_mut() {
                    put(doc);
                }
                restored = !neutral.holds(&state.doc, !shot);
                if withheld.any() {
                    held = Some(entry_of(&state.doc, !shot));
                }
            } else {
                // Edits made before the link (a crop made for a save in
                // preview mode) stay, and the entry stays as it is until the
                // session changes what an entry holds.
                held = Some(entry_of(&state.doc, !shot));
            }
        }
        if let Some(state) = self.edit.as_mut().filter(|_| !marks.is_empty()) {
            let untouched = state.doc.annots.is_empty()
                && state.history.snapshots().all(|d| d.annots.is_empty());
            if untouched {
                state.doc.annots.clone_from(&marks);
                for doc in state.history.snapshots_mut() {
                    doc.annots.clone_from(&marks);
                }
                self.marks_on_disk = marks;
                restored = true;
            }
        }
        let made_on = entry.as_ref().and_then(|e| e.source);
        self.stored = Some(StoreLink {
            path,
            fingerprint,
            base: entry.clone(),
            on_disk: entry,
            written_at: None,
            source: still.map(|(source, _)| source),
            size: still.map(|(_, size)| size),
            annots: !shot,
            held,
            unwritten: false,
            stale: false,
        });
        if restored {
            // The preview bake and the graded texture were of the file.
            self.preview_bake = None;
        }
        match made_on.filter(|_| withheld.look) {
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
    fn store_source(&self, path: &Path) -> Option<(SourceKind, (u32, u32))> {
        let frame = self.library.still(path)?;
        let source = match frame.raw {
            Some(_) => SourceKind::Raw,
            None => SourceKind::Srgb,
        };
        Some((
            source,
            frame.orientation.apply_to_size(frame.width, frame.height),
        ))
    }

    /// Write the entry if it is behind the document. `now` is `None` for the
    /// writes that cannot wait (leaving the session, the file, the app);
    /// otherwise a write waits for the pointer to come up and for a second
    /// since the last one, and asks for the frame that will make it.
    pub(super) fn store_write(&mut self, now: Option<(Instant, bool, &egui::Context)>) {
        if !now.is_some_and(|(_, pointer_down, _)| pointer_down) {
            self.write_marks(now.map(|(now, _, ctx)| (now, ctx)));
        }
        // A still just written over is decoded again before its size is
        // known; until then only a write that cannot wait goes ahead.
        if let Some(size) = self
            .stored
            .as_ref()
            .filter(|l| l.source.is_some() && l.size.is_none())
            .map(|l| self.store_source(&l.path).map(|(_, size)| size))
        {
            if let Some(link) = &mut self.stored {
                link.size = size;
            }
        }
        let want = {
            let (Some(link), Some(state)) = (&mut self.stored, &self.edit) else {
                return;
            };
            if state.path != link.path {
                return;
            }
            if link.source.is_some() && link.size.is_none() && now.is_some() {
                return;
            }
            // What a save over the file baked in is not written again
            // (`EditState::baked`).
            if state.baked {
                return;
            }
            if !link.behind(&state.doc) {
                // The entry already holds what the session would write.
                link.unwritten = false;
                return;
            }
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
            link.want(&state.doc)
        };
        let Some(store) = self.edit_store() else {
            return;
        };
        let Some(link) = &mut self.stored else { return };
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

    /// A save wrote over the file itself: its edits are in the file now, and
    /// an entry that put them on again would be the grade, the marks or the
    /// cut twice. The entry its old bytes had goes — `was`, taken when the
    /// save was asked for, which is still known when the session has since
    /// moved on to another file — and a session still on it is tied to the
    /// new file's content. A link to any other file is not touched.
    ///
    /// `carried`: the save came from a session with no link, which never
    /// put the entry on, and this is the document it baked. The entry is not
    /// in the file then, and moves to the new bytes, as much of it as still
    /// means the same thing on them (`StoredEdit::through_save`).
    pub(super) fn store_overwritten(
        &mut self,
        dest: &Path,
        was: Option<Fingerprint>,
        carried: Option<&EditDoc>,
    ) {
        let unlinked = !self.stored.as_ref().is_some_and(|l| l.path == dest);
        if let (Some(baked), true, Some(old)) = (carried, unlinked, was) {
            self.store_carry(dest, old, baked);
            return;
        }
        let linked = self.stored.as_ref().filter(|l| l.path == dest);
        let old: Vec<Fingerprint> = linked
            .map(|l| l.fingerprint)
            .into_iter()
            .chain(was)
            .collect();
        if let Some(store) = self.edit_store() {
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
        match Fingerprint::of(dest) {
            Ok(fingerprint) => {
                link.fingerprint = fingerprint;
                link.base = None;
                link.on_disk = None;
                link.held = None;
                // A still is the size the save made it, which is known once
                // it has been decoded again (`store_write`).
                link.size = None;
                link.written_at = None;
                // The picture on screen and the file agree again.
                link.stale = false;
            }
            Err(_) => self.stored = None,
        }
    }

    /// The entry of `dest`'s old bytes (`old`), put under its new bytes,
    /// which a save wrote from `baked`.
    fn store_carry(&mut self, dest: &Path, old: Fingerprint, baked: &EditDoc) {
        let Some(store) = self.edit_store() else {
            return;
        };
        let Some(entry) = store.load_fp(old) else {
            return;
        };
        let Ok(new) = Fingerprint::of(dest) else {
            return;
        };
        if new == old {
            return;
        }
        let entry = entry.through_save(baked);
        let moved = match entry.is_neutral() {
            true => Ok(()),
            false => store.save_fp(new, dest, &entry),
        }
        .and_then(|()| store.remove_fp(old));
        if let Err(e) = moved {
            log::warn!("edit store: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use dlv_doc::Orientation;

    fn linked(path: &str, on_disk: Option<StoredEdit>) -> StoreLink {
        StoreLink {
            path: PathBuf::from(path),
            fingerprint: Fingerprint(7),
            base: on_disk.clone(),
            on_disk,
            written_at: None,
            source: Some(SourceKind::Srgb),
            size: Some((4000, 3000)),
            annots: true,
            held: None,
            unwritten: false,
            stale: false,
        }
    }

    /// An entry put back only in part is not written over until the session
    /// changes something — and then the session is the entry, made on what
    /// the session is made on. An entry from before the source and the size
    /// were recorded is not rewritten for being opened, and an edit back at
    /// neutral is no entry.
    #[test]
    fn a_partly_restored_entry_is_kept_until_the_session_changes_it() {
        let mut on_raw = StoredEdit::default();
        on_raw.grade.exposure = 1.2;
        on_raw.orient = Orientation::Rotate90;
        let on_raw = on_raw.on(SourceKind::Raw, Some((5202, 3465)));
        // Opened on the preview: only the turn went back.
        let mut doc = EditDoc::default();
        let withheld = on_raw.apply_for(&mut doc, SourceKind::Srgb, (5184, 3456));
        assert!(withheld.look);
        let mut link = StoreLink {
            size: Some((5184, 3456)),
            held: Some(StoredEdit::from_doc(&doc)),
            ..linked("/pics/IMG_1.CR2", Some(on_raw))
        };
        assert!(!link.behind(&doc), "left alone, frame after frame");
        assert!(!link.behind(&doc));
        // A change: the session's edit, made on the preview.
        let mut changed = doc.clone();
        changed.grade.contrast = 1.2;
        assert!(link.behind(&changed), "written");
        let want = link.want(&changed);
        assert_eq!(
            want,
            Some(StoredEdit::from_doc(&changed).on(SourceKind::Srgb, Some((5184, 3456))))
        );
        assert_eq!(link.held, None, "let go of");
        link.on_disk = want;
        assert!(!link.behind(&changed), "written: up to date");
        // Changed back, it is written back: the hold does not return.
        assert!(link.behind(&doc));

        // An entry with no source or size, put back whole: no write.
        let mut old = StoredEdit::default();
        old.grade.exposure = 0.5;
        let mut link = linked("/pics/a.jpg", Some(old.clone()));
        let mut doc = EditDoc::default();
        old.apply_to(&mut doc);
        assert!(!link.behind(&doc));
        // Back to neutral: no entry.
        assert!(link.behind(&EditDoc::default()));
        assert_eq!(link.want(&EditDoc::default()), None);
    }

    /// The annotations, the trim and the cuts are part of the entry like the
    /// grade: a change to any of them puts the entry behind, and a session
    /// of nothing but marks is an entry. A kept screenshot's entry holds no
    /// annotations, so its marks neither put it behind nor go into it.
    #[test]
    fn marks_and_trims_are_written_and_a_screenshots_marks_are_not() {
        use dlv_doc::edit::{Annot, AnnotOp, Point, Style};
        let arrow = Annot::always(AnnotOp::Arrow {
            from: Point::new(1.0, 1.0),
            to: Point::new(50.0, 40.0),
            style: Style::default(),
        });
        let mut marked = EditDoc::default();
        marked.annots.push(arrow.clone());
        let mut clip = StoreLink {
            source: None,
            size: None,
            ..linked("/clips/a.mp4", None)
        };
        assert!(clip.behind(&marked));
        assert_eq!(
            clip.want(&marked).map(|e| e.annots),
            Some(vec![arrow.clone()])
        );
        assert_eq!(clip.want(&marked).and_then(|e| e.source), None);
        clip.on_disk = clip.want(&marked);
        assert!(!clip.behind(&marked));
        marked.trim = Some((0, 2_000_000));
        assert!(clip.behind(&marked), "a trim is a change");
        clip.on_disk = clip.want(&marked);
        marked.cuts.push((500_000, 900_000));
        assert!(clip.behind(&marked), "and so is a cut");

        let mut shot = StoreLink {
            annots: false,
            ..linked("/shots/s/s.png", None)
        };
        let mut drawn = EditDoc::default();
        drawn.annots.push(arrow);
        assert!(!shot.behind(&drawn), "its marks are not the entry's");
        assert_eq!(shot.want(&drawn), None);
        drawn.grade.exposure = 0.4;
        assert!(shot.behind(&drawn));
        let want = shot.want(&drawn).unwrap();
        assert!(want.annots.is_empty(), "no marks in the entry");
        assert_eq!(want.grade.exposure, 0.4);
    }

    /// A failed write leaves the entry behind the session: it is said once
    /// per run of failures, and until a write succeeds, leaving the session
    /// loses its edits like any other unsaved edit.
    #[test]
    fn an_unwritten_entry_keeps_nothing() {
        let path = PathBuf::from("/pics/a.jpg");
        let mut link = linked("/pics/a.jpg", None);
        let mut graded = EditDoc::default();
        graded.grade.exposure = 0.8;
        graded.crop = Some(dlv_doc::edit::Rect::from_size(10.0, 10.0));
        let want = Some(StoredEdit::from_doc(&graded));
        let lost = |link: &StoreLink| {
            let kept = link.keeps(&path);
            super::super::leaving::lost_on_leaving(&graded, kept, kept)
        };

        assert!(link.keeps(&path) && lost(&link).is_clean(), "written: kept");
        assert_eq!(
            link.wrote(want.clone(), Err("disk full".into())),
            Some("disk full".to_string()),
            "the first failure is said"
        );
        assert_eq!(link.on_disk, None, "nothing is on disk");
        assert!(!link.keeps(&path));
        let gone = lost(&link);
        assert_eq!(gone.grade, graded.grade, "the grade is lost");
        assert_eq!(gone.crop, graded.crop, "and the crop");
        assert_eq!(
            link.wrote(want.clone(), Err("disk full".into())),
            None,
            "the same run is not said again"
        );
        assert_eq!(link.wrote(want.clone(), Ok(())), None);
        assert_eq!(link.on_disk, want);
        assert!(lost(&link).is_clean(), "written again: kept");
        assert!(!link.keeps(Path::new("/pics/b.jpg")), "another file's");
    }

    // ── The app around it: real files, real workers, a store in a temp
    //    folder ────────────────────────────────────────────────────────────

    use dlv_doc::edit::{Annot, AnnotOp, FillValue, Point, Style};

    use super::super::save::Dest;

    fn app_on(path: &Path, store: &Store) -> App {
        let launch = super::super::LaunchOptions {
            edit: false,
            info: false,
            autoplay: false,
            screenshot: None,
        };
        let library = crate::state::Library::start(Some(path), None);
        let mut app = App::new(Some(path.to_path_buf()), library, launch);
        app.store_at = Some(store.clone());
        app
    }

    /// Drain the workers until `done`, for at most two minutes.
    fn until(app: &mut App, what: &str, done: impl Fn(&App) -> bool) {
        let end = Instant::now() + Duration::from_secs(120);
        while !done(app) {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            app.poll_workers();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn folder() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        (tmp, dir)
    }

    /// A copy of the fixture `name` in `dir`.
    fn fixture(dir: &Path, name: &str) -> PathBuf {
        let from = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join(name);
        let to = dir.join(name);
        std::fs::copy(&from, &to).unwrap();
        to
    }

    /// A window on `path` with its file read, in view mode.
    fn opened(path: &Path, store: &Store) -> App {
        let mut app = app_on(path, store);
        until(&mut app, "the file", |a| {
            a.library.get(path).is_some() && !a.library.in_flight(path)
        });
        app
    }

    /// `Tab`: edit mode on the file, its session opened.
    fn enter(app: &mut App) {
        app.toggle_edit();
        assert!(app.edit_mode, "edit mode is on");
        assert!(app.edit.is_some(), "with a session");
    }

    /// One undoable change to the session.
    fn edit(app: &mut App, change: impl FnOnce(&mut EditDoc)) {
        let state = app.edit.as_mut().unwrap();
        state.checkpoint();
        change(&mut state.doc);
    }

    /// Save the session to `dest`, and wait for it to land. A clip's save
    /// walks its frames on the window's GPU, which a test does not have: its
    /// landing is played instead, the file written over by a copy of itself
    /// with a few more bytes, as the worker would hand it back.
    fn save(app: &mut App, dest: Dest) {
        let clip = app
            .edit
            .as_ref()
            .is_some_and(|s| s.media == crate::edit::Media::Video);
        if !clip {
            app.save_edits(dest, None);
            until(app, "the save", |a| {
                a.pending_saves.is_empty() && !a.saver.as_ref().is_some_and(|s| s.is_busy())
            });
            assert!(
                !app.toasts.message().unwrap_or_default().contains("failed"),
                "{:?}",
                app.toasts.message()
            );
            return;
        }
        let state = app.edit.as_ref().unwrap();
        let (path, doc) = (state.path.clone(), state.doc.clone());
        let over = matches!(dest, Dest::Overwrite);
        let written = match over {
            true => {
                let mut bytes = std::fs::read(&path).unwrap();
                bytes.extend_from_slice(&[0; 64]);
                std::fs::write(&path, bytes).unwrap();
                path.clone()
            }
            false => {
                let other = path.with_file_name("clip-v1.mp4");
                std::fs::copy(&path, &other).unwrap();
                other
            }
        };
        let was = over.then(|| app.stored.as_ref().map(|l| l.fingerprint));
        app.pending_saves
            .push(super::super::save::PendingSave::of_session(
                9, &path, doc, was,
            ));
        app.finish_save(
            9,
            crate::export::Done::Ok {
                dest: written.clone(),
                dests: vec![written],
                bytes: 1,
                millis: 1,
                overwrite: over,
                snap_us: None,
            },
        );
    }

    fn arrow() -> AnnotOp {
        AnnotOp::Arrow {
            from: Point::new(10.0, 10.0),
            to: Point::new(200.0, 150.0),
            style: Style::default(),
        }
    }

    /// The whole life of a kept edit on `name`: made, left without a
    /// question, back with the session and the toast (and not in view
    /// mode), gone with `0`, kept by a save to another file, gone with a save
    /// over the file.
    fn kept_across_a_restart(name: &str, change: impl Fn(&mut EditDoc), check: impl Fn(&EditDoc)) {
        let (_tmp, dir) = folder();
        let path = fixture(&dir, name);
        let store = Store::at(dir.join("data"));

        let mut app = opened(&path, &store);
        enter(&mut app);
        edit(&mut app, &change);
        app.request_quit();
        assert!(app.quit, "{name}: left without a question");
        assert!(app.nav_confirm.is_none(), "{name}");
        let entry = store.load(&path).expect("an entry");
        let mut kept = EditDoc::default();
        entry.apply_to(&mut kept);
        check(&kept);
        drop(app);

        let mut app = opened(&path, &store);
        assert!(app.edit.is_none(), "{name}: view mode shows the file");
        enter(&mut app);
        check(&app.edit.as_ref().unwrap().doc);
        assert_eq!(app.toasts.message(), Some("Edits restored"), "{name}");

        app.reset_edits();
        app.store_write(None);
        assert_eq!(store.load(&path), None, "{name}: 0 leaves no entry");

        edit(&mut app, &change);
        app.store_write(None);
        save(&mut app, Dest::Versioned);
        assert!(
            store.load(&path).is_some(),
            "{name}: a save to another file keeps the entry"
        );

        let before = Fingerprint::of(&path).unwrap();
        save(&mut app, Dest::Overwrite);
        assert_ne!(
            Fingerprint::of(&path).unwrap(),
            before,
            "{name}: written over"
        );
        assert_eq!(store.load_fp(before), None, "{name}: the old entry is gone");
        app.store_write(None);
        assert_eq!(
            store.load(&path),
            None,
            "{name}: and the new bytes have none"
        );
    }

    #[test]
    fn a_stills_marks_and_grade_are_kept_across_a_restart() {
        kept_across_a_restart(
            "a-red-800x600.png",
            |doc| {
                doc.annots.push(Annot::always(arrow()));
                doc.grade.exposure = 0.5;
            },
            |doc| {
                assert_eq!(doc.annots, vec![Annot::always(arrow())]);
                assert_eq!(doc.grade.exposure, 0.5);
            },
        );
    }

    #[test]
    fn a_pdfs_marks_are_kept_across_a_restart() {
        if crate::state::no_pdfium() {
            return;
        }
        kept_across_a_restart(
            "n-doc-3p.pdf",
            |doc| doc.annots.push(Annot::paged(arrow(), 1)),
            |doc| assert_eq!(doc.annots, vec![Annot::paged(arrow(), 1)]),
        );
    }

    #[test]
    fn a_clips_trim_and_cut_are_kept_across_a_restart() {
        kept_across_a_restart(
            "k-clip-3s.mp4",
            |doc| {
                doc.trim = Some((500_000, 2_500_000));
                doc.cuts.push((1_000_000, 1_400_000));
                doc.gain_db = 3.0;
            },
            |doc| {
                assert_eq!(doc.trim, Some((500_000, 2_500_000)));
                assert_eq!(doc.cuts, vec![(1_000_000, 1_400_000)]);
                assert_eq!(doc.gain_db, 3.0);
            },
        );
    }

    /// A form answer is never written to the store: leaving a PDF with one
    /// still asks, about the answer alone, and the entry holds only the
    /// mark.
    #[test]
    fn a_typed_form_answer_still_asks_and_is_not_kept() {
        if crate::state::no_pdfium() {
            return;
        }
        let (_tmp, dir) = folder();
        let path = fixture(&dir, "q-form.pdf");
        let store = Store::at(dir.join("data"));
        let mut app = opened(&path, &store);
        enter(&mut app);
        edit(&mut app, |doc| {
            doc.annots.push(Annot::paged(arrow(), 0));
            doc.set_fill(0, 0, FillValue::Text("my secret answer".to_string()));
        });
        app.request_quit();
        assert!(!app.quit, "asked");
        assert!(app.nav_confirm.is_some());
        let question = app.toasts.message().unwrap_or_default().to_string();
        assert!(question.contains("1 field"), "{question}");
        assert!(!question.contains("annotation"), "{question}");
        let fp = Fingerprint::of(&path).unwrap();
        let text = std::fs::read_to_string(store.entry_path(fp)).unwrap();
        assert!(!text.contains("my secret answer"), "{text}");
        assert_eq!(store.load_fp(fp).unwrap().annots.len(), 1);
    }

    /// A kept screenshot's marks stay in its `marks.json`, and its entry
    /// holds the rest of its edit without them.
    #[test]
    fn a_kept_screenshots_marks_stay_beside_it() {
        let (_tmp, dir) = folder();
        let shots = dir.join("shot");
        std::fs::create_dir_all(&shots).unwrap();
        let path = fixture(&shots, "a-red-800x600.png");
        let store = Store::at(dir.join("data"));
        let mut app = opened(&path, &store);
        app.screenshot = Some((path.clone(), path.clone()));
        enter(&mut app);
        edit(&mut app, |doc| {
            doc.annots.push(Annot::always(arrow()));
            doc.grade.exposure = 0.4;
        });
        app.request_quit();
        assert!(app.quit, "left without a question");
        let entry = store.load(&path).expect("an entry");
        assert!(entry.annots.is_empty(), "no marks in the entry");
        assert_eq!(entry.grade.exposure, 0.4);
        assert_eq!(
            dlv_doc::kept::load_marks(&path),
            vec![Annot::always(arrow())]
        );
    }

    /// An entry that cannot be written keeps nothing, so leaving asks.
    #[test]
    fn a_failed_entry_write_still_asks() {
        let (_tmp, dir) = folder();
        let path = fixture(&dir, "a-red-800x600.png");
        let root = dir.join("data");
        std::fs::create_dir_all(&root).unwrap();
        // A file where the entries' folder should be.
        std::fs::write(root.join("edits"), b"in the way").unwrap();
        let store = Store::at(&root);
        let mut app = opened(&path, &store);
        enter(&mut app);
        edit(&mut app, |doc| doc.grade.exposure = 0.5);
        app.request_quit();
        assert!(!app.quit, "asked");
        assert!(app.nav_confirm.is_some());
        assert!(app.stored.as_ref().is_some_and(|l| l.unwritten));
    }

    /// A form answered in preview mode, then edit mode: the entry comes
    /// back under the answer and is the floor of the undo history. The next
    /// mark is added to the entry, not written over it.
    #[test]
    fn an_answer_given_first_still_gets_the_entry_back_as_the_floor() {
        if crate::state::no_pdfium() {
            return;
        }
        let (_tmp, dir) = folder();
        let path = fixture(&dir, "q-form.pdf");
        let store = Store::at(dir.join("data"));
        let first = Annot::paged(arrow(), 0);
        let mut app = opened(&path, &store);
        enter(&mut app);
        edit(&mut app, |doc| doc.annots.push(first.clone()));
        app.request_quit();
        assert!(app.quit);
        drop(app);

        let mut app = opened(&path, &store);
        let answer = FillValue::Text("an answer".to_string());
        app.answer(0, 0, answer.clone());
        assert!(app.stored.is_none(), "preview mode: no link");
        enter(&mut app);
        assert!(app.stored.is_some());
        let doc = &app.edit.as_ref().unwrap().doc;
        assert_eq!(doc.annots, vec![first.clone()], "the entry is back");
        assert_eq!(doc.fill_for(0, 0), Some(&answer), "and the answer kept");
        assert_eq!(app.toasts.message(), Some("Edits restored"));

        let second = Annot::paged(arrow(), 1);
        edit(&mut app, |doc| doc.annots.push(second.clone()));
        app.store_write(None);
        assert_eq!(
            store.load(&path).unwrap().annots,
            vec![first.clone(), second],
            "added to, not written over"
        );

        let state = app.edit.as_mut().unwrap();
        assert!(state.undo() && state.undo(), "the mark, then the answer");
        assert!(!state.history.can_undo());
        assert_eq!(state.doc.annots, vec![first], "the floor");
        assert!(state.doc.fills.is_empty());
    }

    /// Wait for every save to land.
    fn landed(app: &mut App) {
        until(app, "the save", |a| {
            a.pending_saves.is_empty() && !a.saver.as_ref().is_some_and(|s| s.is_busy())
        });
    }

    /// Edited while a save over the file ran: what the save baked in is not
    /// written to the new bytes' entry, and leaving asks, even after undo
    /// to clean and redo. A save over the file with nothing done since is
    /// back to normal.
    #[test]
    fn edits_made_during_an_overwrite_are_not_stored_twice() {
        let (_tmp, dir) = folder();
        let path = fixture(&dir, "a-red-800x600.png");
        let store = Store::at(dir.join("data"));
        let mut app = opened(&path, &store);
        enter(&mut app);
        edit(&mut app, |doc| doc.grade.exposure = 0.5);
        app.store_write(None);
        let before = Fingerprint::of(&path).unwrap();
        assert!(store.load_fp(before).is_some());

        app.save_edits(Dest::Overwrite, None);
        // Before the save lands.
        edit(&mut app, |doc| doc.grade.contrast = 1.3);
        landed(&mut app);
        assert_ne!(Fingerprint::of(&path).unwrap(), before, "written over");
        assert_eq!(store.load_fp(before), None, "the old entry is gone");
        app.store_write(None);
        assert_eq!(store.load(&path), None, "the baked grade is not kept again");
        assert!(app.edits_lost_by_leaving().is_some(), "leaving asks");

        // Undone to clean, a frame, and redone: still not kept.
        let state = app.edit.as_mut().unwrap();
        assert!(state.undo() && state.undo());
        assert!(state.doc.is_clean());
        app.store_write(None);
        let state = app.edit.as_mut().unwrap();
        assert!(state.redo() && state.redo());
        assert_eq!(state.doc.grade.exposure, 0.5);
        app.store_write(None);
        assert_eq!(store.load(&path), None, "redone: still not kept");
        assert!(app.edits_lost_by_leaving().is_some(), "and leaving asks");

        // Saved over again with nothing done since: back to normal.
        until(&mut app, "the new file", |a| {
            a.library.get(&path).is_some() && !a.library.in_flight(&path)
        });
        save(&mut app, Dest::Overwrite);
        assert!(app.edit.as_ref().unwrap().doc.is_clean(), "saved");
        edit(&mut app, |doc| doc.grade.contrast = 1.1);
        app.store_write(None);
        assert_eq!(store.load(&path).map(|e| e.grade.contrast), Some(1.1));
        assert!(app.edits_lost_by_leaving().is_none());
    }

    /// The same from preview mode: the entry is carried to the new bytes,
    /// and the session, edited during the save and then taken into edit
    /// mode, still writes nothing of what the save baked.
    #[test]
    fn edits_made_during_a_preview_mode_overwrite_are_not_stored_twice() {
        let (_tmp, dir) = folder();
        let path = fixture(&dir, "a-red-800x600.png");
        let store = Store::at(dir.join("data"));
        let mut kept = StoredEdit::default();
        kept.grade.exposure = 0.5;
        store
            .save(&path, &kept.on(SourceKind::Srgb, Some((800, 600))))
            .unwrap();

        let mut app = opened(&path, &store);
        app.ensure_save_session();
        edit(&mut app, |doc| doc.orient = Orientation::Rotate180);
        app.save_edits(Dest::Overwrite, None);
        edit(&mut app, |doc| doc.grade.contrast = 1.2);
        landed(&mut app);
        let carried = store.load(&path).expect("carried");
        assert_eq!(carried.grade.exposure, 0.5);

        until(&mut app, "the new file", |a| {
            a.library.get(&path).is_some() && !a.library.in_flight(&path)
        });
        enter(&mut app);
        assert!(app.stored.is_some(), "linked");
        edit(&mut app, |doc| doc.grade.contrast = 1.4);
        app.store_write(None);
        assert_eq!(store.load(&path), Some(carried), "nothing of the session");
        assert!(app.edits_lost_by_leaving().is_some(), "leaving asks");
    }

    /// A picture with a pattern on it, so a crop or a mark out of place
    /// shows.
    fn pattern(path: &Path, w: u32, h: u32) {
        image::RgbaImage::from_fn(w, h, |x, y| {
            let check = ((x / 8 + y / 8) % 2) as u8 * 200;
            image::Rgba([(x * 255 / w) as u8, (y * 255 / h) as u8, check, 255])
        })
        .save(path)
        .unwrap();
    }

    /// `path` baked with `doc`.
    fn bake(path: &Path, doc: &EditDoc) -> image::RgbaImage {
        let img = image::open(path).unwrap().to_rgba8();
        let out = dlv_doc::save::bake(
            img.width(),
            img.height(),
            img.as_raw(),
            Orientation::Normal,
            doc,
        )
        .unwrap();
        image::RgbaImage::from_raw(out.width, out.height, out.rgba).unwrap()
    }

    /// A picture with a turned, straightened, cropped and marked entry,
    /// turned by `turn` and saved over in preview mode: the carried entry
    /// on the new file makes the picture the old entry made, turned. The
    /// largest difference of any channel.
    fn carried_through(turn: Orientation) -> u8 {
        let (_tmp, dir) = folder();
        let path = dir.join("p.png");
        pattern(&path, 160, 100);
        let store = Store::at(dir.join("data"));
        // In the grid the entry's quarter turn makes: 100 × 160.
        let entry = StoredEdit {
            annots: vec![Annot::always(AnnotOp::Arrow {
                from: Point::new(15.0, 30.0),
                to: Point::new(70.0, 120.0),
                style: Style::default(),
            })],
            crop: Some(dlv_doc::edit::Rect {
                x0: 12.0,
                y0: 22.0,
                x1: 82.0,
                y1: 132.0,
            }),
            orient: Orientation::Rotate90,
            straighten: 2.0,
            ..StoredEdit::default()
        };
        let mut entry = entry.on(SourceKind::Srgb, Some((160, 100)));
        entry.grade.exposure = 0.4;
        store.save(&path, &entry).unwrap();
        let mut made = EditDoc::default();
        entry.apply_to(&mut made);
        let made = bake(&path, &made);
        let expected = match turn {
            Orientation::Rotate90 => image::imageops::rotate90(&made),
            Orientation::Rotate180 => image::imageops::rotate180(&made),
            Orientation::FlipH => image::imageops::flip_horizontal(&made),
            _ => unreachable!(),
        };

        let mut app = opened(&path, &store);
        app.ensure_save_session();
        edit(&mut app, |doc| doc.orient = turn);
        save(&mut app, Dest::Overwrite);
        let carried = store.load(&path).expect("carried");
        let size = image::image_dimensions(&path).unwrap();
        let mut doc = EditDoc::default();
        let withheld = carried.apply_for(&mut doc, SourceKind::Srgb, size);
        assert!(!withheld.any(), "{turn:?}: all of it goes back");
        let got = bake(&path, &doc);

        assert_eq!(got.dimensions(), expected.dimensions(), "{turn:?}");
        // Resampling the straighten on a turned grid rounds a few edge
        // pixels the other way; anything out of place would be many.
        let off = got
            .as_raw()
            .chunks(4)
            .zip(expected.as_raw().chunks(4))
            .filter(|(a, b)| a.iter().zip(*b).any(|(a, b)| a.abs_diff(*b) > 2))
            .count();
        assert!(
            off * 100 < got.as_raw().len() / 4,
            "{turn:?}: {off} pixels off"
        );
        got.as_raw()
            .iter()
            .zip(expected.as_raw())
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap()
    }

    #[test]
    fn an_entry_carried_through_a_preview_mode_turn_stays_on_the_same_pixels() {
        for turn in [
            Orientation::Rotate90,
            Orientation::Rotate180,
            Orientation::FlipH,
        ] {
            let worst = carried_through(turn);
            eprintln!("{turn:?}: worst channel difference {worst}");
            assert!(worst <= 16, "{turn:?}: {worst}");
        }
    }

    /// A save that baked a crop leaves the entry's frame behind and carries
    /// its look.
    #[test]
    fn a_preview_mode_crop_carries_only_the_look() {
        let (_tmp, dir) = folder();
        let path = dir.join("p.png");
        pattern(&path, 160, 100);
        let store = Store::at(dir.join("data"));
        let mut entry = StoredEdit {
            crop: Some(dlv_doc::edit::Rect::from_size(50.0, 50.0)),
            annots: vec![Annot::always(arrow())],
            ..StoredEdit::default()
        }
        .on(SourceKind::Srgb, Some((160, 100)));
        entry.grade.exposure = 0.4;
        store.save(&path, &entry).unwrap();

        let mut app = opened(&path, &store);
        app.ensure_save_session();
        edit(&mut app, |doc| {
            doc.crop = Some(dlv_doc::edit::Rect::from_size(120.0, 80.0))
        });
        save(&mut app, Dest::Overwrite);
        let carried = store.load(&path).expect("carried");
        assert_eq!(carried.grade.exposure, 0.4);
        assert_eq!(carried.crop, None);
        assert!(carried.annots.is_empty());
    }

    /// While edits are made the entry is written once the pointer is up and
    /// at most once a second.
    #[test]
    fn the_entry_is_written_with_the_pointer_up_and_once_a_second() {
        let (_tmp, dir) = folder();
        let path = fixture(&dir, "a-red-800x600.png");
        let store = Store::at(dir.join("data"));
        let ctx = egui::Context::default();
        let mut app = opened(&path, &store);
        enter(&mut app);
        let exposure = |store: &Store| store.load(&path).map(|e| e.grade.exposure);

        edit(&mut app, |doc| doc.grade.exposure = 0.2);
        app.store_write(Some((Instant::now(), true, &ctx)));
        assert_eq!(exposure(&store), None, "not with the pointer down");
        app.store_write(Some((Instant::now(), false, &ctx)));
        assert_eq!(exposure(&store), Some(0.2), "written once it is up");

        edit(&mut app, |doc| doc.grade.exposure = 0.4);
        app.store_write(Some((Instant::now(), false, &ctx)));
        assert_eq!(exposure(&store), Some(0.2), "not within a second");
        let later = Instant::now() + STORE_EVERY + Duration::from_millis(50);
        app.store_write(Some((later, false, &ctx)));
        assert_eq!(exposure(&store), Some(0.4), "written a second on");
    }

    /// Moving to the next file writes the entry at once, whatever the
    /// throttle says, and asks nothing.
    #[test]
    fn moving_to_the_next_file_writes_the_entry() {
        let (_tmp, dir) = folder();
        let a = fixture(&dir, "a-red-800x600.png");
        let b = fixture(&dir, "b-blue-1200x900.png");
        let store = Store::at(dir.join("data"));
        let mut app = opened(&a, &store);
        until(&mut app, "the folder", |a| a.siblings.len() == 2);
        enter(&mut app);
        edit(&mut app, |doc| doc.grade.exposure = 0.6);
        app.navigate(1, Instant::now(), false);
        assert!(app.nav_confirm.is_none(), "asked nothing");
        assert_eq!(app.path(), b);
        assert_eq!(store.load(&a).map(|e| e.grade.exposure), Some(0.6));
    }
}
