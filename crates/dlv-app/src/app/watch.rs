//! The open file and its folder, watched on disk (§6 M12's live reload, for
//! every kind that is read rather than played).
//!
//! Polled, every [`RELOAD_POLL`]: the file's modified time and length, and on
//! every second poll the folder's modified time. No inotify: a `stat` twice a
//! second is nothing, and it needs no thread and no dependency.
//!
//! The poll runs where the workers' results are polled (`about_to_wait`),
//! outside any frame, and asks for a frame only when something changed. An
//! idle window with a file open draws nothing between polls.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::state::{file_stamp, Doc, Stamp};

use super::App;

/// How often the open file is looked at on disk (§6 M12). Half a second is
/// the number §6 asks for: a `stat` costs nothing, and a reload anybody
/// notices waiting for is not a live reload.
pub(super) const RELOAD_POLL: Duration = Duration::from_millis(500);

/// The notice when the file changed under unsaved edits.
pub(super) const CHANGED_UNDER_EDITS: &str =
    "The file changed on disk — your edits are still here, so the view is not reloading";

/// The poll's clock, and the open file as the last poll saw it.
#[derive(Default)]
pub(super) struct Watch {
    /// When the next poll is due. `None` means at the next chance.
    next: Option<Instant>,
    /// Polls so far. The odd ones look at the folder too.
    beat: u64,
    file: Option<FileWatch>,
}

impl Watch {
    /// Is a poll due at `now`? When it is, the clock moves on, and the answer
    /// says whether this poll also looks at the folder.
    fn due(&mut self, now: Instant) -> Option<bool> {
        if self.next.is_some_and(|next| now < next) {
            return None;
        }
        self.next = Some(now + RELOAD_POLL);
        self.beat += 1;
        Some(self.beat % 2 == 1)
    }

    /// Poll at the next chance, the folder included: the window has just been
    /// shown again.
    pub(super) fn wake(&mut self) {
        self.next = None;
        self.beat = 0;
    }
}

/// The open file, as the polls have seen it.
struct FileWatch {
    path: PathBuf,
    /// What the previous poll saw: `None` before the first one, `Some(None)`
    /// for a file that was missing.
    seen: Option<Option<Stamp>>,
    /// The change the unsaved-edits notice was given for, so it is given
    /// once per change and not once per poll.
    warned: Option<Stamp>,
}

impl FileWatch {
    fn new(path: PathBuf) -> FileWatch {
        FileWatch {
            path,
            seen: None,
            warned: None,
        }
    }

    /// One poll's `stamp`, against the `baseline` the loaded document was
    /// read at. A change counts once two polls in a row agree on it, so a
    /// file written in pieces is read once, when it stops changing. A missing
    /// file (deleted, or halfway through a replace) counts for nothing.
    fn observe(&mut self, stamp: Option<Stamp>, baseline: Option<Stamp>) -> Option<Stamp> {
        let previous = self.seen.replace(stamp);
        let stamp = stamp?;
        (Some(stamp) != baseline && previous == Some(Some(stamp))).then_some(stamp)
    }
}

impl App {
    /// **The live reload** (§6 M12): the open file and its folder, looked at
    /// every [`RELOAD_POLL`]. `true` when something changed that needs a
    /// frame.
    ///
    /// The file is watched for every kind that is read rather than played:
    /// stills, animations, documents, drawings, models, prints and fonts. A
    /// video, an audio file or a stream is not. A recording or a download in
    /// progress changes all the time, and reloading under playback is worse
    /// than a stale frame. A changed file is read again in place
    /// ([`Self::reload_in_place`]).
    ///
    /// The folder is watched for every kind, so a new screenshot is one arrow
    /// away without a restart. A listing that came with its own order
    /// (delightfile's, or the command line's) is kept exactly as given.
    ///
    /// **Unsaved edits stop the reload**, and the notice says so once per
    /// change. Re-reading the file would leave the marks floating over a
    /// picture that may have moved under them, and a viewer may not drop
    /// somebody's edits because another program touched the file. Once the
    /// session is clean, a file that still differs reloads then.
    ///
    /// Nothing is looked at while the window is hidden; showing it again
    /// looks at once.
    pub(super) fn tick_watch(&mut self, now: Instant) -> bool {
        if !self.watching() {
            return false;
        }
        let Some(folder_too) = self.watch.due(now) else {
            return false;
        };
        if folder_too {
            self.check_folder();
        }
        self.check_file()
    }

    /// When the loop has to wake up for the next poll, if anything is
    /// watched.
    pub(super) fn watch_deadline(&self) -> Option<Instant> {
        self.watching().then_some(self.watch.next).flatten()
    }

    /// Is there anything to poll at all?
    fn watching(&self) -> bool {
        if self.hidden || !self.has_file() {
            return false;
        }
        let path = self.path();
        !dv_media::is_stream_url(&path) && (self.watches_file(&path) || !self.siblings.is_given())
    }

    /// Is `path` a kind that is read rather than played?
    fn watches_file(&self, path: &Path) -> bool {
        !matches!(self.library.get(path), Some(Doc::Temporal(_)))
    }

    /// A folder listing whose folder changed is listed again. The answer is
    /// adopted with the file on screen still current (`Msg::Siblings`).
    fn check_folder(&mut self) {
        if self.siblings.is_given() {
            return;
        }
        let path = self.path();
        if path.parent().is_none() {
            return;
        }
        // One listing at a time, and the next only from a poll after it:
        // a folder that changes faster than it lists is listed once a poll.
        if self.library.scanning() {
            return;
        }
        let mark = self.siblings.changes();
        if !self.library.listing_current(&path, mark) {
            log::info!("listing the folder of {} again", path.display());
            self.library.scan(&path, mark);
        }
    }

    /// One poll of the open file. `true` when it reloaded or said why not.
    fn check_file(&mut self) -> bool {
        let path = self.path();
        if !self.watches_file(&path) {
            self.watch.file = None;
            return false;
        }
        // The app's own writes: a save over the file is left alone until it
        // lands, and landing takes the new bytes as the baseline.
        if self.saving_over(&path) {
            return false;
        }
        // Still being read, or never asked for: nothing to compare against.
        if self.library.in_flight(&path) {
            return false;
        }
        let Some(baseline) = self.library.baseline(&path) else {
            return false;
        };
        if self.watch.file.as_ref().is_none_or(|f| f.path != path) {
            self.watch.file = Some(FileWatch::new(path.clone()));
        }
        let Some(file) = self.watch.file.as_mut() else {
            return false;
        };
        let Some(stamp) = file.observe(file_stamp(&path), baseline) else {
            return false;
        };
        let dirty = self
            .edit
            .as_ref()
            .is_some_and(|s| s.path == path && s.is_dirty());
        if dirty {
            // The entry is of the old bytes, which no file holds now: it
            // keeps nothing of the session, and leaving asks.
            if let Some(link) = self.stored.as_mut().filter(|l| l.path == path) {
                link.stale = true;
            }
            if file.warned == Some(stamp) {
                return false;
            }
            file.warned = Some(stamp);
            self.toasts.notify(CHANGED_UNDER_EDITS, false);
            return true;
        }
        file.warned = None;
        self.reload_in_place(&path);
        true
    }

    /// Read the file on screen again, keeping the view: the zoom and pan, a
    /// document's page, a model's camera and the background all stay. The old
    /// picture stays up until the new one is ready (`upload_pending`). The
    /// edit session does not: it was of the old bytes.
    fn reload_in_place(&mut self, path: &Path) {
        log::info!("reloading {} — it changed on disk", path.display());
        #[cfg(test)]
        {
            self.reloads += 1;
        }
        // The session was made on the old bytes, and its entry is theirs: it
        // is written out under their fingerprint now and let go of, with
        // the session. A reload only runs with nothing unsaved in it. The
        // next session is tied to the new bytes and gets their own entry.
        if self.stored.as_ref().is_some_and(|l| l.path == path) {
            self.store_close();
        }
        if self.edit.as_ref().is_some_and(|s| s.path == path) {
            self.edit = None;
        }
        self.library.forget(path);
        self.forget_meta(path);
        // The request takes the stamp the next change is measured from.
        self.library.request(path);
        self.reloading = Some(path.to_path_buf());
        // Anything still on its way is a picture of the old bytes.
        self.pending_doc = None;
        self.pending_placeholder = None;
        self.pending_pages.retain(|(p, _)| p != path);
        self.promoted = None;
        self.pending_develop = None;
        self.after_develop = None;
        if self.developing.take().is_some() {
            self.library.cancel_develop();
            self.toasts.clear_sticky_if(super::DEVELOPING);
        }
        // Worked out from the old pixels.
        self.close_grade();
        self.preview_bake = None;
        self.transparency = None;
    }

    /// The reloaded file failed to decode: the old picture goes, so the error
    /// view shows. The next change reloads again.
    pub(super) fn drop_reloaded_picture(&mut self) {
        self.reloading = None;
        self.close_vector();
        self.close_model();
        self.anim = None;
        self.image = None;
        self.placeholder = None;
        self.swapped_at = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn stamp(secs: u64, len: u64) -> Stamp {
        (SystemTime::UNIX_EPOCH + Duration::from_secs(secs), len)
    }

    /// Run the poll over a list of what the disk shows at each tick, with the
    /// clock injected. Each settled change is a reload, which takes the new
    /// stamp as the baseline. Returns the ticks a reload happened on.
    fn run(baseline: Stamp, disk: &[Option<Stamp>]) -> Vec<usize> {
        let t0 = Instant::now();
        let mut watch = Watch::default();
        let mut file = FileWatch::new(PathBuf::from("/x.png"));
        let mut baseline = Some(baseline);
        let mut reloads = Vec::new();
        for (i, on_disk) in disk.iter().enumerate() {
            let now = t0 + RELOAD_POLL * i as u32;
            // A tick between polls does nothing.
            if i > 0 {
                assert_eq!(watch.due(now - RELOAD_POLL / 2), None);
            }
            assert!(watch.due(now).is_some(), "tick {i} is a poll");
            if let Some(changed) = file.observe(*on_disk, baseline) {
                reloads.push(i);
                baseline = Some(changed);
            }
        }
        reloads
    }

    #[test]
    fn a_change_that_then_holds_still_reloads_once() {
        let (a, b) = (stamp(1, 10), stamp(2, 20));
        let disk = [Some(a), Some(b), Some(b), Some(b), Some(b)];
        assert_eq!(run(a, &disk), vec![2]);
    }

    #[test]
    fn a_file_that_keeps_changing_waits_until_it_stops() {
        let a = stamp(1, 10);
        let mut disk: Vec<Option<Stamp>> = (2..8).map(|i| Some(stamp(i, i * 10))).collect();
        let last = stamp(7, 70);
        disk.extend([Some(last), Some(last)]);
        // Every poll differs until the last two of the run of 7s.
        assert_eq!(run(a, &disk), vec![6]);
    }

    #[test]
    fn a_missing_file_changes_nothing_and_reloads_once_back() {
        let (a, b) = (stamp(1, 10), stamp(3, 30));
        let disk = [Some(a), None, None, None, Some(b), Some(b), Some(b)];
        assert_eq!(run(a, &disk), vec![5]);
    }

    #[test]
    fn the_same_bytes_back_after_a_gap_are_not_a_change() {
        let a = stamp(1, 10);
        assert_eq!(
            run(a, &[Some(a), None, Some(a), Some(a)]),
            Vec::<usize>::new()
        );
    }

    #[test]
    fn every_second_poll_looks_at_the_folder_and_a_wake_polls_at_once() {
        let t0 = Instant::now();
        let mut watch = Watch::default();
        let folders: Vec<bool> = (0..4)
            .filter_map(|i| watch.due(t0 + RELOAD_POLL * i))
            .collect();
        assert_eq!(folders, vec![true, false, true, false]);
        watch.wake();
        assert_eq!(watch.due(t0 + RELOAD_POLL * 3), Some(true), "at once");
    }

    // ── The app around it: real files, real workers, the poll's clock
    //    injected ───────────────────────────────────────────────────────────

    /// A `w`×`h` picture of one shade at `path`.
    fn png(path: &Path, w: u32, h: u32, shade: u8) {
        image::RgbaImage::from_pixel(w, h, image::Rgba([shade, 40, 90, 255]))
            .save(path)
            .expect("write a png");
    }

    fn app_on(path: &Path, named: Option<Vec<PathBuf>>) -> App {
        let launch = super::super::LaunchOptions {
            edit: false,
            info: false,
            autoplay: false,
            screenshot: None,
        };
        let library = crate::state::Library::start(Some(path), named);
        App::new(Some(path.to_path_buf()), library, launch)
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

    /// `n` polls, the clock moved on by [`RELOAD_POLL`] before each. How many
    /// of them asked for a frame.
    fn polls(app: &mut App, clock: &mut Instant, n: usize) -> usize {
        (0..n)
            .filter(|_| {
                *clock += RELOAD_POLL;
                app.tick_watch(*clock)
            })
            .count()
    }

    /// The width of the still decoded for `path`, once it is decoded.
    fn width(app: &App, path: &Path) -> Option<u32> {
        match app.library.get(path) {
            Some(Doc::Still(f)) if !app.library.in_flight(path) => Some(f.width),
            _ => None,
        }
    }

    fn folder() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().canonicalize().expect("canonical");
        (tmp, dir)
    }

    /// An idle window with a watched file wakes for each poll and asks for
    /// no frame at all; a change asks for exactly one, and the picture that
    /// lands is the new one.
    #[test]
    fn an_idle_watched_file_draws_nothing_and_a_change_draws_once() {
        let (_tmp, dir) = folder();
        let a = dir.join("a.png");
        png(&a, 8, 8, 10);
        let mut app = app_on(&a, None);
        until(&mut app, "the decode", |app| width(app, &a) == Some(8));
        let mut clock = Instant::now();
        for _ in 0..20 {
            clock += RELOAD_POLL;
            assert!(!app.tick_watch(clock), "an idle poll asked for a frame");
            assert_eq!(app.repaint_at, None, "nor scheduled a repaint");
            assert_eq!(app.watch_deadline(), Some(clock + RELOAD_POLL));
            assert_eq!(app.next_wake(), app.watch_deadline(), "only the poll wakes");
        }
        png(&a, 16, 8, 200);
        assert_eq!(
            polls(&mut app, &mut clock, 6),
            1,
            "one frame, for the reload"
        );
        assert_eq!(app.reloads, 1);
        until(&mut app, "the reload", |app| width(app, &a) == Some(16));
        assert_eq!(polls(&mut app, &mut clock, 6), 0, "and quiet again");
        assert_eq!(app.reloads, 1);
    }

    /// While the window is hidden nothing is polled and nothing wakes the
    /// loop; shown again, it looks at once.
    #[test]
    fn a_hidden_window_polls_nothing_and_looks_again_when_shown() {
        let (_tmp, dir) = folder();
        let a = dir.join("a.png");
        png(&a, 8, 8, 10);
        let mut app = app_on(&a, None);
        until(&mut app, "the decode", |app| width(app, &a) == Some(8));
        let mut clock = Instant::now();
        polls(&mut app, &mut clock, 2);
        app.hidden = true;
        png(&a, 12, 8, 30);
        assert_eq!(polls(&mut app, &mut clock, 6), 0);
        assert_eq!(app.watch_deadline(), None);
        assert_eq!(app.reloads, 0);
        app.hidden = false;
        app.watch.wake();
        // The first look is immediate; the change counts once two agree.
        assert!(!app.tick_watch(clock));
        assert_eq!(polls(&mut app, &mut clock, 1), 1);
        assert_eq!(app.reloads, 1);
    }

    /// A neighbor rewritten after it was preloaded is compared against the
    /// bytes it was decoded from, so it reloads once it is on screen.
    #[test]
    fn a_preloaded_neighbor_rewritten_on_disk_reloads_after_navigation() {
        let (_tmp, dir) = folder();
        let (a, b) = (dir.join("a.png"), dir.join("b.png"));
        png(&a, 8, 8, 10);
        png(&b, 8, 8, 20);
        let mut app = app_on(&a, None);
        until(&mut app, "the preload", |app| {
            app.siblings.len() == 2 && width(app, &b) == Some(8)
        });
        png(&b, 24, 8, 99);
        app.navigate(1, Instant::now(), false);
        assert_eq!(app.siblings.current(), Some(b.as_path()));
        let mut clock = Instant::now();
        assert_eq!(polls(&mut app, &mut clock, 4), 1);
        assert_eq!(app.reloads, 1);
        until(&mut app, "the reload", |app| width(app, &b) == Some(24));
    }

    /// Unsaved edits hold the reload back, with one notice per change. Once
    /// the session is clean the file that still differs reloads.
    #[test]
    fn unsaved_edits_block_the_reload_until_the_session_is_clean() {
        let (_tmp, dir) = folder();
        let a = dir.join("a.png");
        png(&a, 8, 8, 10);
        let mut app = app_on(&a, None);
        until(&mut app, "the decode", |app| width(app, &a) == Some(8));
        let mut state = crate::edit::EditState::new(&a, crate::edit::Media::Still);
        state.doc.grade.exposure = 0.5;
        state.saved = false;
        app.edit = Some(state);
        let mut clock = Instant::now();
        polls(&mut app, &mut clock, 2);

        png(&a, 16, 8, 50);
        assert_eq!(polls(&mut app, &mut clock, 6), 1, "one notice");
        assert_eq!(app.toasts.message(), Some(CHANGED_UNDER_EDITS));
        assert_eq!(app.reloads, 0);
        app.toasts.clear();
        png(&a, 20, 8, 60);
        assert_eq!(
            polls(&mut app, &mut clock, 6),
            1,
            "one more, for the next change"
        );
        assert_eq!(app.reloads, 0);
        assert_eq!(
            width(&app, &a),
            Some(8),
            "the old picture is still the one loaded"
        );

        if let Some(state) = &mut app.edit {
            state.saved = true;
        }
        assert_eq!(polls(&mut app, &mut clock, 2), 1);
        assert_eq!(app.reloads, 1);
        until(&mut app, "the reload", |app| width(app, &a) == Some(20));
    }

    /// The old bytes `a` (8 px wide) with an entry of exposure 0.3, the new
    /// bytes (16 px wide, at `next`) with one of 0.7, and the store, for the
    /// reload tests.
    fn two_kept_versions(
        dir: &Path,
    ) -> (
        PathBuf,
        PathBuf,
        dlv_doc::store::Store,
        dlv_doc::store::Fingerprint,
        dlv_doc::store::Fingerprint,
    ) {
        use dlv_doc::store::{Fingerprint, Store, StoredEdit};
        let a = dir.join("a.png");
        png(&a, 8, 8, 10);
        let next = dir.join("next.bin");
        png(&dir.join("next.png"), 16, 8, 200);
        std::fs::rename(dir.join("next.png"), &next).expect("rename");
        let store = Store::at(dir.join("data"));
        let mut ours = StoredEdit::default();
        ours.grade.exposure = 0.3;
        store.save(&a, &ours).expect("save");
        let mut theirs = StoredEdit::default();
        theirs.grade.exposure = 0.7;
        store.save(&next, &theirs).expect("save");
        let old = Fingerprint::of(&a).expect("fp");
        let new = Fingerprint::of(&next).expect("fp");
        (a, next, store, old, new)
    }

    /// A reload lets go of the session and its link to the old bytes' entry.
    /// The next session is tied to the new bytes: it restores their own
    /// entry, and what it writes goes under their fingerprint, never under
    /// the old one.
    #[test]
    fn a_reload_ties_the_next_session_to_the_new_bytes() {
        let (_tmp, dir) = folder();
        let (a, next, store, old, new) = two_kept_versions(&dir);
        let mut app = app_on(&a, None);
        app.store_at = Some(store.clone());
        until(&mut app, "the decode", |app| width(app, &a) == Some(8));
        app.toggle_edit();
        assert!(app.stored.as_ref().is_some_and(|l| l.fingerprint == old));
        let doc = &app.edit.as_ref().expect("a session").doc;
        assert_eq!(doc.grade.exposure, 0.3, "the old bytes' entry");
        let mut clock = Instant::now();
        polls(&mut app, &mut clock, 2);

        std::fs::copy(&next, &a).expect("replace");
        assert_eq!(polls(&mut app, &mut clock, 6), 1, "one reload");
        assert!(app.edit.is_none(), "the session of the old bytes is gone");
        assert!(app.stored.is_none(), "and its link");
        until(&mut app, "the reload", |app| width(app, &a) == Some(16));
        app.ensure_edit_session();
        let link = app.stored.as_ref().expect("linked again");
        assert_eq!(link.fingerprint, new);
        let doc = &app.edit.as_ref().expect("a session").doc;
        assert_eq!(doc.grade.exposure, 0.7, "the new bytes' own entry");
        assert_eq!(app.toasts.message(), Some("Edits restored"));

        if let Some(state) = &mut app.edit {
            state.checkpoint();
            state.doc.grade.contrast = 1.3;
        }
        app.store_write(None);
        let left = store.load_fp(old).expect("the old bytes' entry");
        assert_eq!(
            (left.grade.exposure, left.grade.contrast),
            (0.3, 1.0),
            "nothing new under the old bytes"
        );
        let written = store.load_fp(new).expect("the new bytes' entry");
        assert_eq!((written.grade.exposure, written.grade.contrast), (0.7, 1.3));
    }

    /// Edit mode turned on after the file changed but before a poll saw it:
    /// the session is on the old picture, so it is tied to no entry. The
    /// reload goes first, and the session that follows it, with the mode
    /// still on, is tied to the new bytes and gets their entry.
    #[test]
    fn a_session_on_the_old_picture_waits_for_the_reload_to_link() {
        let (_tmp, dir) = folder();
        let (a, next, store, _old, new) = two_kept_versions(&dir);
        let mut app = app_on(&a, None);
        app.store_at = Some(store.clone());
        until(&mut app, "the decode", |app| width(app, &a) == Some(8));
        let mut clock = Instant::now();
        polls(&mut app, &mut clock, 2);

        std::fs::copy(&next, &a).expect("replace");
        app.toggle_edit();
        assert!(app.edit.is_some(), "a session on the old picture");
        assert!(app.stored.is_none(), "tied to nothing");
        let doc = &app.edit.as_ref().expect("a session").doc;
        assert_eq!(doc.grade.exposure, 0.0, "and nothing restored");

        assert_eq!(polls(&mut app, &mut clock, 6), 1, "one reload");
        assert!(app.edit.is_none());
        until(&mut app, "the reload", |app| width(app, &a) == Some(16));
        assert!(app.edit_mode, "the mode stays on");
        // What every frame does.
        app.ensure_edit_session();
        let link = app.stored.as_ref().expect("linked");
        assert_eq!(link.fingerprint, new);
        let doc = &app.edit.as_ref().expect("a session").doc;
        assert_eq!(doc.grade.exposure, 0.7, "the new bytes' own entry");
    }

    /// Edits kept in the store, then the file changes on disk under them:
    /// the entry is of bytes no file holds now, so leaving asks.
    #[test]
    fn a_file_changed_under_kept_edits_asks_on_leaving() {
        let (_tmp, dir) = folder();
        let (a, next, store, _old, _new) = two_kept_versions(&dir);
        let mut app = app_on(&a, None);
        app.store_at = Some(store.clone());
        until(&mut app, "the decode", |app| width(app, &a) == Some(8));
        app.toggle_edit();
        if let Some(state) = &mut app.edit {
            state.checkpoint();
            state.doc.grade.contrast = 1.3;
        }
        app.store_write(None);
        assert!(app.edits_lost_by_leaving().is_none(), "kept");
        let mut clock = Instant::now();
        polls(&mut app, &mut clock, 2);

        std::fs::copy(&next, &a).expect("replace");
        polls(&mut app, &mut clock, 6);
        assert!(app.edit.is_some(), "not reloaded under unsaved edits");
        let lost = app.edits_lost_by_leaving().expect("leaving asks");
        assert_eq!(lost.grade.contrast, 1.3);
    }

    /// Saved over, the file and the session agree again: the entry under the
    /// new bytes keeps the session, and leaving asks nothing.
    #[test]
    fn a_save_over_a_changed_file_keeps_edits_again() {
        let (_tmp, dir) = folder();
        let (a, next, store, _old, _new) = two_kept_versions(&dir);
        let mut app = app_on(&a, None);
        app.store_at = Some(store.clone());
        until(&mut app, "the decode", |app| width(app, &a) == Some(8));
        app.toggle_edit();
        if let Some(state) = &mut app.edit {
            state.checkpoint();
            state.doc.grade.contrast = 1.3;
        }
        let mut clock = Instant::now();
        polls(&mut app, &mut clock, 2);
        std::fs::copy(&next, &a).expect("replace");
        polls(&mut app, &mut clock, 6);
        assert!(app.stored.as_ref().is_some_and(|l| l.stale));

        app.save_edits(super::super::save::Dest::Overwrite, None);
        until(&mut app, "the save", |a| {
            a.pending_saves.is_empty() && !a.saver.as_ref().is_some_and(|s| s.is_busy())
        });
        assert!(
            app.stored.as_ref().is_some_and(|l| !l.stale),
            "agreed again"
        );
        if let Some(state) = &mut app.edit {
            state.checkpoint();
            state.doc.grade.contrast = 1.1;
        }
        app.store_write(None);
        assert!(app.edits_lost_by_leaving().is_none(), "kept");
        let kept = store.load(&a).expect("the new bytes' entry");
        assert_eq!(kept.grade.contrast, 1.1);
    }

    /// The app's own writes are not changes from outside: a save over the
    /// file, a rename and a trash with its undo reload nothing.
    #[test]
    fn the_apps_own_writes_reload_nothing() {
        use crate::state::Msg;
        let (_tmp, dir) = folder();
        let (a, b) = (dir.join("a.png"), dir.join("b.png"));
        png(&a, 8, 8, 10);
        png(&b, 8, 8, 20);
        let mut app = app_on(&a, None);
        until(&mut app, "the decode", |app| {
            app.siblings.len() == 2 && width(app, &a) == Some(8)
        });
        let mut clock = Instant::now();
        polls(&mut app, &mut clock, 2);

        // A save over the file: left alone while it runs, and its bytes are
        // the new baseline once it lands.
        app.pending_saves
            .push(super::super::save::PendingSave::over(7, &a));
        png(&a, 32, 8, 50);
        assert_eq!(
            polls(&mut app, &mut clock, 6),
            0,
            "nothing while the save runs"
        );
        app.finish_save(
            7,
            crate::export::Done::Ok {
                dest: a.clone(),
                dests: vec![a.clone()],
                bytes: 1,
                millis: 1,
                overwrite: true,
                snap_us: None,
            },
        );
        until(&mut app, "the saved file", |app| width(app, &a) == Some(32));
        assert_eq!(polls(&mut app, &mut clock, 6), 0, "nor after it landed");

        // A rename.
        app.rename = Some(crate::ui::rename::Rename::start(&a));
        app.commit_rename("renamed.png".to_string());
        let renamed = dir.join("renamed.png");
        assert_eq!(app.siblings.current(), Some(renamed.as_path()));
        until(&mut app, "the renamed file", |app| {
            width(app, &renamed) == Some(32)
        });
        assert_eq!(polls(&mut app, &mut clock, 6), 0);

        // A trash and its undo, with `gio`'s part played by a move.
        let gone = dir.join("trash");
        std::fs::create_dir(&gone).expect("trash folder");
        let trashed = app.trash_in_view(Instant::now()).expect("trashed");
        assert_eq!(trashed, renamed);
        std::fs::rename(&renamed, gone.join("renamed.png")).expect("trash");
        let tx = app.library.sender();
        tx.send(Msg::Trashed(
            renamed.clone(),
            Ok(Some("trash:///renamed.png".into())),
        ))
        .expect("send");
        app.poll_workers();
        assert_eq!(polls(&mut app, &mut clock, 6), 0);
        std::fs::rename(gone.join("renamed.png"), &renamed).expect("untrash");
        tx.send(Msg::Untrashed(renamed.clone(), Ok(())))
            .expect("send");
        until(&mut app, "the restored file", |app| {
            app.siblings.current() == Some(renamed.as_path()) && width(app, &renamed) == Some(32)
        });
        assert_eq!(polls(&mut app, &mut clock, 6), 0);
        assert_eq!(app.reloads, 0);
    }

    /// A listing that came with its order is never listed again, however its
    /// folder changes.
    #[test]
    fn a_given_listing_is_never_rescanned() {
        let (_tmp, dir) = folder();
        let (a, c) = (dir.join("a.png"), dir.join("c.png"));
        png(&a, 8, 8, 10);
        png(&c, 8, 8, 30);
        let mut app = app_on(&a, Some(vec![c.clone(), a.clone()]));
        until(&mut app, "the listing", |app| app.siblings.is_given());
        let before = app.library.scanned().map(|(d, at)| (d.to_path_buf(), at));
        png(&dir.join("b.png"), 8, 8, 20);
        let mut clock = Instant::now();
        polls(&mut app, &mut clock, 8);
        std::thread::sleep(Duration::from_millis(100));
        app.poll_workers();
        let after = app.library.scanned().map(|(d, at)| (d.to_path_buf(), at));
        assert_eq!(after, before, "no scan was asked for");
        assert_eq!(app.siblings.files(), &[c, a.clone()][..]);
        assert_eq!(app.siblings.current(), Some(a.as_path()));
    }

    /// A folder listing gains a file written next to the one on screen, which
    /// stays current. A file deleted under the viewer stays current until it
    /// is left, and is gone from the list after.
    #[test]
    fn a_folder_listing_follows_the_folder_and_keeps_the_current_file() {
        let (_tmp, dir) = folder();
        let (b, d) = (dir.join("b.png"), dir.join("d.png"));
        png(&b, 8, 8, 20);
        png(&d, 8, 8, 40);
        let mut app = app_on(&b, None);
        until(&mut app, "the listing", |app| app.siblings.len() == 2);
        let mut clock = Instant::now();
        polls(&mut app, &mut clock, 2);

        let a = dir.join("a.png");
        png(&a, 8, 8, 10);
        polls(&mut app, &mut clock, 2);
        until(&mut app, "the new listing", |app| app.siblings.len() == 3);
        assert_eq!(app.siblings.files(), &[a.clone(), b.clone(), d.clone()][..]);
        assert_eq!(app.siblings.current(), Some(b.as_path()));
        assert_eq!(app.siblings.index(), 1, "the counter moved with it");

        std::fs::remove_file(&b).expect("delete");
        polls(&mut app, &mut clock, 2);
        until(&mut app, "the listing without it", |app| {
            app.vanished.is_some()
        });
        assert_eq!(app.siblings.current(), Some(b.as_path()), "still on screen");
        assert_eq!(app.siblings.len(), 3);
        assert_eq!(app.reloads, 0, "a missing file is not a change");
        app.navigate(1, Instant::now(), false);
        assert_eq!(app.siblings.current(), Some(d.as_path()));
        assert_eq!(app.siblings.files(), &[a, d][..]);
    }

    // ── The folder scan, answered by hand ──────────────────────────────────

    /// An app whose scans the test answers. The launch scan is already
    /// asked for and waiting on `scans`.
    fn app_unscanned(path: &Path) -> (App, std::sync::mpsc::Receiver<crate::state::Scan>) {
        let launch = super::super::LaunchOptions {
            edit: false,
            info: false,
            autoplay: false,
            screenshot: None,
        };
        let (library, scans) = crate::state::Library::start_unscanned(path);
        (App::new(Some(path.to_path_buf()), library, launch), scans)
    }

    /// Answer a scan for `path` with `files`, as the worker would.
    fn answer(app: &mut App, path: &Path, files: &[&PathBuf], mark: u64) {
        let files = files.iter().map(|p| p.to_path_buf()).collect();
        app.library
            .sender()
            .send(crate::state::Msg::Siblings {
                path: path.to_path_buf(),
                files,
                given: false,
                mark,
            })
            .expect("send");
        app.poll_workers();
    }

    /// A new file in the folder, a moment after the last look at it, so the
    /// folder's modified time moves even on a coarse clock.
    fn add_file(path: &Path) {
        std::thread::sleep(Duration::from_millis(20));
        png(path, 8, 8, 70);
    }

    /// The scans asked for so far and not yet read: (path, mark) each.
    fn asked(scans: &std::sync::mpsc::Receiver<crate::state::Scan>) -> Vec<(PathBuf, u64)> {
        scans
            .try_iter()
            .map(|(path, _, mark)| (path, mark))
            .collect()
    }

    /// A folder that changed again while it was being listed still gets the
    /// listing. The next poll, not the answer, asks for exactly one more
    /// scan, whose answer settles it.
    #[test]
    fn an_answer_after_a_newer_folder_change_is_adopted_and_scanned_once_more() {
        let (_tmp, dir) = folder();
        let (a, b, c) = (dir.join("a.png"), dir.join("b.png"), dir.join("c.png"));
        png(&a, 8, 8, 10);
        png(&b, 8, 8, 20);
        let (mut app, scans) = app_unscanned(&a);
        assert_eq!(asked(&scans), vec![(a.clone(), 0)], "the launch scan");

        add_file(&c);
        answer(&mut app, &a, &[&a, &b], 0);
        assert_eq!(app.siblings.files(), &[a.clone(), b.clone()][..], "adopted");
        assert!(asked(&scans).is_empty(), "nothing until the next poll");
        assert!(!app.library.scanning());
        app.check_folder();
        assert_eq!(asked(&scans), vec![(a.clone(), 0)], "one more scan");

        answer(&mut app, &a, &[&a, &b, &c], 0);
        assert_eq!(app.siblings.files(), &[a.clone(), b, c][..]);
        assert_eq!(app.siblings.current(), Some(a.as_path()));
        app.check_folder();
        assert!(asked(&scans).is_empty(), "and no more");
    }

    /// Changes seen while a scan runs are answered by one scan after it,
    /// however many there were, asked by the first poll after its answer.
    #[test]
    fn scans_do_not_pile_up_while_one_is_running() {
        let (_tmp, dir) = folder();
        let a = dir.join("a.png");
        png(&a, 8, 8, 10);
        let (mut app, scans) = app_unscanned(&a);
        assert_eq!(asked(&scans).len(), 1, "the launch scan");

        let mut added = Vec::new();
        for i in 0..5 {
            let p = dir.join(format!("n{i}.png"));
            add_file(&p);
            app.check_folder();
            added.push(p);
        }
        assert!(asked(&scans).is_empty(), "nothing while the first runs");

        answer(&mut app, &a, &[&a], 0);
        assert_eq!(app.siblings.files(), &[a.clone()][..], "adopted");
        assert!(asked(&scans).is_empty(), "nothing until the next poll");
        assert!(!app.library.scanning());
        app.check_folder();
        assert_eq!(asked(&scans), vec![(a.clone(), 0)], "exactly one after it");
        app.check_folder();
        assert!(asked(&scans).is_empty(), "the folder is being listed");

        let mut all: Vec<&PathBuf> = vec![&a];
        all.extend(&added);
        answer(&mut app, &a, &all, 0);
        assert_eq!(app.siblings.len(), 6);
        app.check_folder();
        assert!(asked(&scans).is_empty(), "settled");
    }

    /// A listing asked for before the app renamed the file is dropped: it
    /// still names the old file. One more scan is asked, and its answer is
    /// adopted.
    #[test]
    fn an_answer_from_before_the_apps_own_rename_is_dropped() {
        let (_tmp, dir) = folder();
        let (a, b) = (dir.join("a.png"), dir.join("b.png"));
        png(&a, 8, 8, 10);
        png(&b, 8, 8, 20);
        let (mut app, scans) = app_unscanned(&a);
        assert_eq!(asked(&scans), vec![(a.clone(), 0)]);
        until(&mut app, "the decode", |app| width(app, &a) == Some(8));

        app.rename = Some(crate::ui::rename::Rename::start(&a));
        app.commit_rename("renamed.png".to_string());
        let renamed = dir.join("renamed.png");
        assert_eq!(app.siblings.files(), &[renamed.clone()][..]);

        answer(&mut app, &a, &[&a, &b], 0);
        assert_eq!(app.siblings.files(), &[renamed.clone()][..], "dropped");
        assert_eq!(app.siblings.current(), Some(renamed.as_path()));
        let mark = app.siblings.changes();
        assert_ne!(mark, 0);
        assert_eq!(
            asked(&scans),
            vec![(renamed.clone(), mark)],
            "one more scan"
        );

        answer(&mut app, &renamed, &[&b, &renamed], mark);
        assert_eq!(app.siblings.files(), &[b, renamed.clone()][..], "adopted");
        assert_eq!(app.siblings.current(), Some(renamed.as_path()));
        assert!(asked(&scans).is_empty());
    }

    /// A rename in a listing that came with its order keeps the file where
    /// it was.
    #[test]
    fn a_rename_in_a_given_listing_keeps_its_position() {
        let (_tmp, dir) = folder();
        let (a, b, c) = (dir.join("a.png"), dir.join("b.png"), dir.join("c.png"));
        for (p, shade) in [(&a, 10), (&b, 20), (&c, 30)] {
            png(p, 8, 8, shade);
        }
        let mut app = app_on(&b, Some(vec![c.clone(), b.clone(), a.clone()]));
        until(&mut app, "the listing", |app| app.siblings.is_given());
        until(&mut app, "the decode", |app| width(app, &b) == Some(8));

        app.rename = Some(crate::ui::rename::Rename::start(&b));
        app.commit_rename("z.png".to_string());
        let z = dir.join("z.png");
        let mut clock = Instant::now();
        polls(&mut app, &mut clock, 4);
        app.poll_workers();
        assert_eq!(app.siblings.files(), &[c, z.clone(), a][..]);
        assert_eq!(app.siblings.current(), Some(z.as_path()));
    }

    /// Undoing a trash in a listing that came with its order puts the file
    /// back where it was taken out, not beside the file on screen.
    #[test]
    fn undoing_a_trash_in_a_given_listing_puts_the_file_back_in_place() {
        use crate::state::Msg;
        let (_tmp, dir) = folder();
        let (a, b, c) = (dir.join("a.png"), dir.join("b.png"), dir.join("c.png"));
        for (p, shade) in [(&a, 10), (&b, 20), (&c, 30)] {
            png(p, 8, 8, shade);
        }
        let mut app = app_on(&a, Some(vec![a.clone(), b.clone(), c.clone()]));
        until(&mut app, "the listing", |app| app.siblings.is_given());
        app.navigate(2, Instant::now(), false);
        assert_eq!(app.siblings.current(), Some(c.as_path()));

        // `gio`'s part played by a move.
        let gone = dir.join("trash");
        std::fs::create_dir(&gone).expect("trash folder");
        assert_eq!(app.trash_in_view(Instant::now()), Some(c.clone()));
        std::fs::rename(&c, gone.join("c.png")).expect("trash");
        let tx = app.library.sender();
        tx.send(Msg::Trashed(c.clone(), Ok(Some("trash:///c.png".into()))))
            .expect("send");
        app.poll_workers();
        assert_eq!(app.siblings.files(), &[a.clone(), b.clone()][..]);
        assert_eq!(app.siblings.current(), Some(b.as_path()));

        std::fs::rename(gone.join("c.png"), &c).expect("untrash");
        tx.send(Msg::Untrashed(c.clone(), Ok(()))).expect("send");
        app.poll_workers();
        assert_eq!(app.siblings.files(), &[a, b, c.clone()][..]);
        assert_eq!(app.siblings.current(), Some(c.as_path()));
    }
}
