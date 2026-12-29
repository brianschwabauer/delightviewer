//! A looping animated still: the decoded frames, the clock they play against,
//! the one texture they share, and the cache of frames baked for preview mode.

use std::sync::Arc;
use std::time::{Duration, Instant};

use dlv_doc::{Animation, Orientation};

use super::Texture;

/// A looping animated still (§4.2): the decoded frames, the clock they play
/// against, and the single egui texture they take turns living in.
///
/// One texture, updated in place, not one per frame: a 200-frame animation
/// would otherwise be 200 live GPU textures for a picture that shows one of
/// them at a time.
pub(super) struct AnimState {
    anim: Arc<Animation>,
    started: Instant,
    /// Which frame the texture currently holds, and the document it was
    /// uploaded through — both, because the edit is applied on the frame's way
    /// to the texture and a slider move has to re-upload the frame that is
    /// already showing.
    index: Option<(usize, dlv_doc::edit::EditDoc, bool)>,
    texture: Option<egui::TextureHandle>,
    /// Where the clock stopped, when `Space` froze it (§6 M6). The animation
    /// keeps looping while it is annotated — this is the deliberate escape
    /// hatch for lining an arrow up on one frame, not a transport.
    pub(super) frozen_at: Option<i64>,
    /// The graded copy's buffer, kept between ticks. A loop is ten frames a
    /// second and a frame is megabytes: allocating a fresh `Vec` for each one
    /// is a per-frame allocation and free of the whole picture, for a buffer
    /// that is the same size every time.
    scratch: Vec<u8>,
    /// Frames already baked, for the document they were baked from.
    baked: BakeCache,
}

/// Preview mode's baked animation frames, held for as long as the document
/// they came from stands.
///
/// A looping animation with edits on it re-bakes the *same* frames over and
/// over — `save::bake` per frame, ten times a second, forever. Cached, a loop
/// pays for each frame once and then costs nothing but the upload.
///
/// The key is the whole `(EditDoc, fully)` pair, so any edit at all empties
/// it: a stale bake is a wrong picture, and there is no partial invalidation
/// worth having when a single grade slider changes every pixel of every frame.
#[derive(Default)]
struct BakeCache {
    key: Option<(dlv_doc::edit::EditDoc, bool)>,
    frames: std::collections::HashMap<usize, Arc<dlv_doc::save::Baked>>,
    bytes: usize,
}

impl BakeCache {
    /// Frame `index` baked through `edit`, from the cache when it is there.
    ///
    /// Capped by the decode's own [`FRAME_BUDGET_BYTES`]: the frames it is
    /// caching were themselves admitted under that budget, so at worst this
    /// holds a second copy of an animation that already fit in memory. Past
    /// the cap it simply stops adding — the frames already in stay in, which
    /// for a loop means the beginning is cached and the tail re-bakes, rather
    /// than an eviction cycle that caches nothing.
    ///
    /// [`FRAME_BUDGET_BYTES`]: dlv_doc::animated::FRAME_BUDGET_BYTES
    fn get_or_bake(
        &mut self,
        index: usize,
        edit: &dlv_doc::edit::EditDoc,
        fully: bool,
        bake: impl FnOnce() -> Option<dlv_doc::save::Baked>,
    ) -> Option<Arc<dlv_doc::save::Baked>> {
        if self
            .key
            .as_ref()
            .is_none_or(|(d, f)| d != edit || *f != fully)
        {
            self.frames.clear();
            self.bytes = 0;
            self.key = Some((edit.clone(), fully));
        }
        if let Some(hit) = self.frames.get(&index) {
            return Some(hit.clone());
        }
        let baked = Arc::new(bake()?);
        if self.bytes + baked.rgba.len() <= dlv_doc::animated::FRAME_BUDGET_BYTES {
            self.bytes += baked.rgba.len();
            self.frames.insert(index, baked.clone());
        }
        Some(baked)
    }
}

impl AnimState {
    pub(super) fn new(anim: Arc<Animation>) -> AnimState {
        AnimState {
            anim,
            started: Instant::now(),
            index: None,
            texture: None,
            frozen_at: None,
            scratch: Vec::new(),
            baked: BakeCache::default(),
        }
    }

    /// Microseconds into the loop, respecting a freeze.
    pub(super) fn elapsed(&self, now: Instant) -> i64 {
        match self.frozen_at {
            Some(t) => t,
            None => now.saturating_duration_since(self.started).as_micros() as i64,
        }
    }

    /// `Space` in edit mode. Returns true if it is now frozen. Resuming puts
    /// the clock back where it stopped rather than at frame 0, so a freeze is
    /// invisible to the loop it interrupted.
    pub(super) fn toggle_freeze(&mut self, now: Instant) -> bool {
        match self.frozen_at.take() {
            Some(t) => {
                self.started = now - Duration::from_micros(t.max(0) as u64);
                false
            }
            None => {
                self.frozen_at = Some(self.elapsed(now));
                true
            }
        }
    }

    /// The frame due at `now`, uploaded if it is not the one already up.
    /// `None` means nothing changed and the last texture still stands.
    ///
    /// `edit` is the live preview: the frame goes through the CPU on its way
    /// into the texture, by **the bake's own functions** — `grade::apply`, or
    /// (when `fully` is set) the whole of `save::bake`. Not the still
    /// pipeline's GPU pass, because that one caches its source by path and a
    /// new source arrives here ten times a second; and not a second WGSL
    /// shader, because then the preview and the file would be two computations
    /// instead of one. At the identity it is a no-op and nothing is copied.
    ///
    /// `fully` is the difference between the two previews. Edit mode grades
    /// only, and paints the annotations over the texture with egui so a drag
    /// stays live; preview mode bakes everything — annotations, crop, and the
    /// real mosaic behind a `Pixelate` — because it is showing the file, not
    /// an editor.
    pub(super) fn tick(
        &mut self,
        ctx: &egui::Context,
        now: Instant,
        edit: &dlv_doc::edit::EditDoc,
        fully: bool,
    ) -> Option<Texture> {
        let want = self.anim.frame_at(self.elapsed(now));
        if self
            .index
            .as_ref()
            .is_some_and(|(i, doc, f)| *i == want && doc == edit && *f == fully)
            && self.texture.is_some()
        {
            return None;
        }
        // The `Arc` is cloned so the frames can be read while the bake cache —
        // which lives on the same struct — is written.
        let anim = self.anim.clone();
        let frame = anim.frames.get(want)?;
        let mut size = (anim.width, anim.height);
        let image = if fully && !edit.is_clean() {
            let baked = self.baked.get_or_bake(want, edit, fully, || {
                // The animation is decoded upright, so the bake must not rotate.
                dlv_doc::save::bake(
                    anim.width,
                    anim.height,
                    &frame.rgba,
                    Orientation::Normal,
                    edit,
                )
                .ok()
            })?;
            size = (baked.width, baked.height);
            egui::ColorImage::from_rgba_unmultiplied(
                [baked.width as usize, baked.height as usize],
                &baked.rgba,
            )
        } else if edit.grade.is_identity() {
            egui::ColorImage::from_rgba_unmultiplied(
                [size.0 as usize, size.1 as usize],
                &frame.rgba,
            )
        } else {
            // Into the scratch buffer rather than a fresh one: same bytes, no
            // allocation, and `clone_from` reuses the capacity it already has.
            self.scratch.clear();
            self.scratch.extend_from_slice(&frame.rgba);
            dlv_doc::grade::apply(&mut self.scratch, &edit.grade);
            egui::ColorImage::from_rgba_unmultiplied(
                [size.0 as usize, size.1 as usize],
                &self.scratch,
            )
        };
        match &mut self.texture {
            // A full bake can change the size (a crop), and egui's `set`
            // wants the handle's own dimensions — so a resize gets a fresh
            // texture rather than an assertion.
            Some(handle) if handle.size() == [size.0 as usize, size.1 as usize] => {
                handle.set(image, egui::TextureOptions::LINEAR)
            }
            _ => {
                self.texture =
                    Some(ctx.load_texture("animation", image, egui::TextureOptions::LINEAR))
            }
        }
        self.index = Some((want, edit.clone(), fully));
        let handle = self.texture.as_ref()?;
        Some(Texture {
            id: handle.id(),
            _handle: Some(handle.clone()),
            size,
            orientation: Orientation::Normal,
            user: Orientation::Normal,
        })
    }

    /// When the next frame is due — the repaint policy's deadline, so a slow
    /// animation costs slow repaints. A frozen animation is due nothing.
    pub(super) fn next_deadline(&self, now: Instant) -> Instant {
        if self.frozen_at.is_some() {
            return now + Duration::from_secs(3600);
        }
        let elapsed = now.saturating_duration_since(self.started).as_micros() as i64;
        let total = self.anim.total_us().max(1);
        let mut t = elapsed.rem_euclid(total);
        let mut acc = 0i64;
        for f in &self.anim.frames {
            acc += f.delay_us;
            if t < f.delay_us {
                return now
                    + Duration::from_micros((acc - elapsed.rem_euclid(total)).max(1) as u64);
            }
            t -= f.delay_us;
        }
        now + Duration::from_millis(16)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use dlv_doc::{AnimFrame, GradeParams};

    fn animation(n: usize) -> Arc<Animation> {
        Arc::new(Animation {
            width: 4,
            height: 2,
            frames: (0..n)
                .map(|i| AnimFrame {
                    rgba: [(20 + i * 20) as u8, 90, 90, 255].repeat(8),
                    delay_us: 100_000,
                })
                .collect(),
            complete: true,
        })
    }

    /// §6 M6's freeze: `Space` stops the clock where it is, and resuming picks
    /// the loop back up from there rather than restarting it.
    #[test]
    fn a_freeze_holds_its_frame_and_resumes_where_it_stopped() {
        let mut state = AnimState::new(animation(10));
        let t0 = Instant::now();
        state.started = t0 - Duration::from_micros(350_000);
        assert_eq!(state.anim.frame_at(state.elapsed(t0)), 3);

        assert!(state.toggle_freeze(t0));
        // Time passes and the frame does not.
        let later = t0 + Duration::from_secs(5);
        assert_eq!(state.anim.frame_at(state.elapsed(later)), 3);
        // A frozen animation asks for no repaints.
        assert!(state.next_deadline(later) > later + Duration::from_secs(60));

        assert!(!state.toggle_freeze(later));
        // Still frame 3, not frame 0: the loop was picked up, not restarted.
        assert_eq!(state.anim.frame_at(state.elapsed(later)), 3);
        assert_eq!(
            state
                .anim
                .frame_at(state.elapsed(later + Duration::from_micros(200_000))),
            5
        );
    }

    /// The grade is part of the upload's cache key: moving a slider has to
    /// re-upload the frame that is already on screen, and *not* moving one
    /// must not re-upload anything.
    #[test]
    fn the_grade_is_part_of_what_makes_a_frame_stale() {
        let ctx = egui::Context::default();
        let mut state = AnimState::new(animation(4));
        let now = Instant::now();
        state.frozen_at = Some(0);

        let identity = dlv_doc::edit::EditDoc::default();
        assert!(
            state.tick(&ctx, now, &identity, false).is_some(),
            "first upload"
        );
        assert!(
            state.tick(&ctx, now, &identity, false).is_none(),
            "nothing changed, nothing uploaded"
        );

        let lifted = dlv_doc::edit::EditDoc {
            grade: GradeParams {
                exposure: 1.0,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(
            state.tick(&ctx, now, &lifted, false).is_some(),
            "a slider moved and the frame did not re-upload"
        );
        assert!(state.tick(&ctx, now, &lifted, false).is_none());
        // …and back to neutral is a change too.
        assert!(state.tick(&ctx, now, &identity, false).is_some());
    }

    /// Preview mode's animated frame is the **baked** frame: a crop changes
    /// the texture's size, and an annotation is in the pixels rather than
    /// painted over them.
    #[test]
    fn a_preview_frame_is_baked_crop_and_all() {
        use dlv_doc::edit::{AnnotOp, Rect, Style};

        let ctx = egui::Context::default();
        let mut state = AnimState::new(animation(4));
        let now = Instant::now();
        state.frozen_at = Some(0);

        let doc = dlv_doc::edit::EditDoc {
            crop: Some(Rect {
                x0: 1.0,
                y0: 0.0,
                x1: 3.0,
                y1: 2.0,
            }),
            annots: vec![AnnotOp::Rect {
                rect: Rect {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 2.0,
                    y1: 1.0,
                },
                style: Style::default(),
                angle: 0.0,
            }
            .into()],
            ..Default::default()
        };
        // Edit mode leaves the frame at its own size: the crop is a window and
        // the annotation is painted over the top.
        let live = state.tick(&ctx, now, &doc, false).expect("live upload");
        assert_eq!(live.size, (4, 2));
        // Preview mode bakes, so the texture *is* the crop.
        let baked = state.tick(&ctx, now, &doc, true).expect("baked upload");
        assert_eq!(baked.size, (2, 2));
        // …and asking for the same thing twice uploads once.
        assert!(state.tick(&ctx, now, &doc, true).is_none());
    }
}
