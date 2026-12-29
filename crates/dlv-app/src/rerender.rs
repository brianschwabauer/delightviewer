//! §4.4 — the vector re-render pipeline.
//!
//! A vector page is drawn from a raster, and the raster is only ever as sharp
//! as the resolution it was made at. Zooming a PDF therefore has to *re-draw*
//! it, and the whole design problem is doing that without the picture ever
//! flickering, jumping or disappearing:
//!
//! 1. **Debounce.** Any change to the zoom restarts a 220 ms timer. A pinch
//!    that sweeps from 1× to 4× produces one re-render, not forty.
//! 2. **Density.** When the timer fires, `density = ceil(scale)` clamped to
//!    1..=4, and the page is rasterized at `fit_size × density`. If that is the
//!    size already on screen, nothing happens at all.
//! 3. **Atomic swap.** The worker returns pixels; the main thread uploads them
//!    into a *fresh* texture and only then points the view at it. The old
//!    texture stays live and on screen until the frame the new one is drawn —
//!    the picture goes from bilinear-blurry to sharp between two frames and is
//!    never blank in between.
//!
//! **The density is not monotonic.** Zooming back out drops it to 1 again and
//! frees the 4× raster, rather than keeping the sharpest one ever made. A
//! Letter page at 4× in this window is a 1856×2400 texture — 17 MB — and four
//! of those in the page cache is 70 MB held for a zoom the user has left.
//! Memory over monotonicity; the cost is one re-render if they zoom back in,
//! which the debounce already hides.
//!
//! ## Why the swap cannot move the picture
//!
//! Because the view transform never sees the raster at all. A page's *content
//! size* is its size in points at 96 dpi (`dlv_doc::vector::nominal_size`),
//! which does not depend on density; `draw_item` fits that into the viewport
//! and scales it, and the texture is sampled with normalized UVs. Density 3
//! produces a texture with nine times the pixels and **the same shape**, so the
//! quad it is drawn on is identical to the pixel. That is the entire answer to
//! "the transform math must account for density".

use std::path::PathBuf;
use std::time::{Duration, Instant};

use dlv_doc::vector::{density_for_scale, nominal_size, raster_size};
use dlv_doc::{Orientation, VectorInfo};
use egui_wgpu::wgpu;

use crate::gesture::{fit_size, Vec2};
use crate::state::PageRaster;

/// §4.4's debounce. Long enough that a continuous pinch renders once, short
/// enough that letting go and reading feels immediate.
pub const DEBOUNCE: Duration = Duration::from_millis(220);

/// §4.4's page-texture LRU. Four is the page on screen plus its neighbors in
/// both directions and one to spare, which is exactly what ↑/↓ walking a
/// document touches.
pub const PAGE_CACHE_CAPACITY: usize = 4;

/// egui samples user textures as sRGB-encoded values, and that is what both
/// back ends produce — so `Unorm`, not `UnormSrgb` (the same reasoning as
/// `video.rs`).
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// What a render was asked for. The *requested* size, not the size that came
/// back: a back end is free to round, and comparing against what we asked for
/// is what stops "the answer is not what I wanted" from re-requesting forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderKey {
    pub page: usize,
    pub width: u32,
    pub height: u32,
}

struct Entry {
    key: RenderKey,
    /// Held only to keep the texture alive behind the registered view.
    _texture: wgpu::Texture,
    id: egui::TextureId,
    /// Bump counter for the LRU.
    used: u64,
    /// A picture of the file as it was before a reload: drawn until its
    /// replacement lands, never counted as the page being rendered.
    stale: bool,
}

/// The registered page textures, most recent last.
pub struct PageCache {
    entries: Vec<Entry>,
    clock: u64,
}

impl PageCache {
    fn new() -> PageCache {
        PageCache {
            entries: Vec::new(),
            clock: 0,
        }
    }

    /// The texture for `page`, whatever resolution it was last made at, marked
    /// as just used.
    fn get(&mut self, page: usize) -> Option<(egui::TextureId, RenderKey)> {
        self.clock += 1;
        let clock = self.clock;
        let entry = self.entries.iter_mut().find(|e| e.key.page == page)?;
        entry.used = clock;
        Some((entry.id, entry.key))
    }

    fn has(&self, page: usize) -> bool {
        self.entries.iter().any(|e| e.key.page == page && !e.stale)
    }

    /// After a reload: free every page but `from`, which stays as a stale
    /// stand-in for `to` until a fresh raster of `to` replaces it.
    fn keep_stale(&mut self, renderer: &mut egui_wgpu::Renderer, from: usize, to: usize) {
        for entry in std::mem::take(&mut self.entries) {
            if entry.key.page == from {
                self.entries.push(Entry {
                    key: RenderKey {
                        page: to,
                        ..entry.key
                    },
                    stale: true,
                    ..entry
                });
            } else {
                renderer.free_texture(&entry.id);
            }
        }
    }

    /// Upload a finished raster into a brand-new texture, replacing any older
    /// one for the same page. Nothing is freed until the new texture exists,
    /// which is what makes the swap atomic.
    fn insert(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        renderer: &mut egui_wgpu::Renderer,
        key: RenderKey,
        raster: &PageRaster,
        protect: &[usize],
    ) {
        let (width, height) = (raster.width.max(1), raster.height.max(1));
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("dlv-vector-page"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &raster.rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let id = renderer.register_native_texture(device, &view, wgpu::FilterMode::Linear);

        // The outgoing texture for this page goes only now, with its
        // replacement already uploaded and registered.
        self.drop_page(renderer, key.page);
        self.clock += 1;
        self.entries.push(Entry {
            key,
            _texture: texture,
            id,
            used: self.clock,
            stale: false,
        });
        self.evict(renderer, protect);
    }

    fn drop_page(&mut self, renderer: &mut egui_wgpu::Renderer, page: usize) {
        if let Some(i) = self.entries.iter().position(|e| e.key.page == page) {
            let entry = self.entries.remove(i);
            renderer.free_texture(&entry.id);
        }
    }

    /// Trim to [`PAGE_CACHE_CAPACITY`], never touching a page the app is
    /// currently drawing (freeing a registered texture invalidates the id the
    /// view is still holding — the same trap `after_file_change` avoids for
    /// video frames).
    fn evict(&mut self, renderer: &mut egui_wgpu::Renderer, protect: &[usize]) {
        while self.entries.len() > PAGE_CACHE_CAPACITY {
            let victim = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| !protect.contains(&e.key.page))
                .min_by_key(|(_, e)| e.used)
                .map(|(i, _)| i);
            let Some(i) = victim else { return };
            let entry = self.entries.remove(i);
            renderer.free_texture(&entry.id);
        }
    }

    fn clear(&mut self, renderer: &mut egui_wgpu::Renderer) {
        for entry in self.entries.drain(..) {
            renderer.free_texture(&entry.id);
        }
    }
}

/// A page that is ready to draw.
pub struct PageTexture {
    pub id: egui::TextureId,
    /// The page's nominal size in pixels — *not* the raster's. See the module
    /// docs: this is what keeps the on-screen scale continuous across a swap.
    pub size: (u32, u32),
    pub orientation: Orientation,
}

/// Everything the app keeps about the open vector document.
pub struct VectorView {
    pub path: PathBuf,
    pub info: VectorInfo,
    /// The page on screen.
    pub page: usize,
    cache: PageCache,
    /// The key of the raster currently displayed for `page`.
    current: Option<RenderKey>,
    /// A render the worker has been asked for and has not answered.
    pending: Option<RenderKey>,
    /// The last render that came back as an error. Remembered so the debounce
    /// does not ask for the same broken raster four times a second; see
    /// [`VectorView::failed`].
    failed: Option<RenderKey>,
    /// When the debounce started; `None` means nothing is wanted.
    dirty_since: Option<Instant>,
    /// The scale the last frame was evaluated at, so a zoom *change* can reset
    /// the debounce even when the density bucket has not moved yet.
    last_scale: f32,
    /// A page navigation waiting for its raster: the target page and which way
    /// it is being approached from. The current page keeps drawing until this
    /// resolves, which is §4.4's "no blank flash" for page nav.
    switching: Option<(usize, i32)>,
    /// Set while the first page has never been drawn, so the app knows to put a
    /// page-shaped rectangle up instead of nothing.
    pub first_page_drawn: bool,
}

impl VectorView {
    pub fn new(path: PathBuf, info: VectorInfo) -> VectorView {
        VectorView {
            path,
            info,
            page: 0,
            cache: PageCache::new(),
            current: None,
            pending: None,
            failed: None,
            dirty_since: None,
            last_scale: 1.0,
            switching: None,
            first_page_drawn: false,
        }
    }

    /// Open on `page` rather than on the first one.
    ///
    /// For the one case where a document is re-read and the reader has not
    /// gone anywhere: an **overwrite** rewrites the file under the view, and
    /// coming back to page 1 of a document you were reading page 12 of is the
    /// save throwing away your place. There is no texture for it yet, so the
    /// page-shaped blank stands in for the moment it takes to rasterize —
    /// which is exactly what a cold open does.
    pub fn start_on(&mut self, page: usize) {
        self.page = page.min(self.page_count().saturating_sub(1));
    }

    pub fn page_count(&self) -> usize {
        self.info.page_count()
    }

    /// The page's nominal pixel size — the content size the gesture layer and
    /// `draw_item` work in.
    pub fn nominal(&self) -> (u32, u32) {
        nominal_size(self.info.page_size(self.page))
    }

    /// The texture to draw this frame, if any has ever arrived.
    pub fn texture(&mut self) -> Option<PageTexture> {
        let (id, _) = self.cache.get(self.page)?;
        Some(PageTexture {
            id,
            size: self.nominal(),
            orientation: Orientation::Normal,
        })
    }

    /// The texture for a page that is **not** the one on screen, if the cache
    /// happens to hold it — what the swipe draws above and below the page it
    /// is carrying, so the two move as one strip.
    ///
    /// It does not touch the LRU: a page nobody has turned to is not a page
    /// that has been used, and letting a neighbor outrank the page you are
    /// reading is how a cache of four starts evicting the wrong thing.
    pub fn peek(&self, page: usize) -> Option<PageTexture> {
        let entry = self
            .cache
            .entries
            .iter()
            .find(|e| e.key.page == page && !e.stale)?;
        Some(PageTexture {
            id: entry.id,
            size: nominal_size(self.info.page_size(page)),
            orientation: Orientation::Normal,
        })
    }

    /// The page **before** and the page **after** the one on screen, as far as
    /// the document goes.
    pub fn neighbors(&self) -> (Option<usize>, Option<usize>) {
        let count = self.page_count();
        (
            self.page.checked_sub(1),
            (self.page + 1 < count).then_some(self.page + 1),
        )
    }

    /// A neighboring page worth rendering while nothing else is, or `None`.
    ///
    /// **The swipe is why this exists.** A vertical drag shows two pages
    /// sliding together, and a page with no texture cannot slide; asking for
    /// it at the moment the finger goes down is asking for a rasterize inside
    /// a gesture, which is exactly the stall the whole pipeline is arranged to
    /// avoid. So the neighbors are drawn *before* they are wanted, on the
    /// condition that costs nothing: only once the page on screen is showing
    /// the raster it wants, with the debounce quiet and no render in flight.
    /// A zoom therefore always wins the worker, and a document being read at
    /// rest quietly acquires its two neighbors.
    ///
    /// Forward first: reading is forward, and the next page is the one the
    /// hand is about to ask for.
    pub fn prerender(&self, viewport: Vec2, scale: f32) -> Option<RenderKey> {
        if self.pending.is_some() || self.dirty_since.is_some() || self.switching.is_some() {
            return None;
        }
        // Only with the page on screen already right. Anything else means the
        // reader's own page is the one that needs the worker.
        if self.current != Some(self.wanted(viewport, scale, self.page)) {
            return None;
        }
        let want = next_neighbor(self.page, self.page_count(), |p| self.cache.has(p))?;
        let key = self.wanted(viewport, scale, want);
        // A neighbor that failed is not worth asking for every frame; it will
        // be asked for again the moment it is actually turned to.
        (Some(key) != self.failed).then_some(key)
    }

    /// A render this view asked for came back as an error.
    ///
    /// The answer never arrives, so without this `pending` stays set for good
    /// and [`VectorView::tick`] refuses to dispatch anything while it is: one
    /// failed rasterize — a file rewritten under the view, a page the back end
    /// chokes on — would kill every zoom and every page turn for the rest of
    /// the document. A page turn waiting on that render is dropped too, since
    /// the texture it was waiting for is not coming.
    ///
    /// The key is *remembered* rather than simply forgotten, because `tick`
    /// would otherwise re-arm the debounce on the very next frame and ask for
    /// the same broken raster four times a second. It is not poisoned: a zoom,
    /// a page turn, or a reload all ask again.
    pub fn failed(&mut self) {
        self.failed = self.pending.take();
        self.switching = None;
        self.dirty_since = None;
    }

    /// Note a render this view asked for outside [`VectorView::tick`] — the
    /// neighbor prerender, whose answer has to be waited for like any other
    /// so that two frames do not queue the same page twice.
    pub fn requested(&mut self, key: RenderKey) {
        self.pending = Some(key);
    }

    /// The raster size this page wants right now, given the viewport and zoom.
    ///
    /// `viewport` and the result are in **physical pixels**: the raster has to
    /// match the framebuffer, not egui's logical points, or a HiDPI display
    /// would be soft at density 1.
    fn wanted(&self, viewport: Vec2, scale: f32, page: usize) -> RenderKey {
        let page_pt = self.info.page_size(page);
        let nominal = nominal_size(page_pt);
        let fit = fit_size(Vec2::new(nominal.0 as f32, nominal.1 as f32), viewport);
        let density = density_for_scale(scale);
        let (width, height) = raster_size(page_pt, (fit.x, fit.y), density);
        RenderKey {
            page,
            width,
            height,
        }
    }

    /// One frame of the debounce (§4.4). Returns a render to dispatch.
    pub fn tick(&mut self, viewport: Vec2, scale: f32, now: Instant) -> Option<RenderKey> {
        let wanted = self.wanted(viewport, scale, self.page);
        let zoom_changed = (scale - self.last_scale).abs() > 1e-4;
        self.last_scale = scale;

        // Wanting something else again clears the failure: what is remembered
        // is one broken render, not a document that may never render.
        if self.failed.is_some() && self.failed != Some(wanted) {
            self.failed = None;
        }

        if Some(wanted) == self.current
            || Some(wanted) == self.pending
            || Some(wanted) == self.failed
        {
            // Already showing it, already asked for it, or just watched it fail.
            self.dirty_since = None;
        } else if zoom_changed || self.dirty_since.is_none() {
            // Every zoom event restarts the timer, so a continuous gesture
            // costs one render at the end rather than one per frame.
            self.dirty_since = Some(now);
        }

        let started = self.dirty_since?;
        if now.duration_since(started) < DEBOUNCE || self.pending.is_some() {
            return None;
        }
        self.dirty_since = None;
        self.pending = Some(wanted);
        log::debug!(
            "vector: re-render page {} at {}x{} (scale {scale:.2})",
            wanted.page + 1,
            wanted.width,
            wanted.height
        );
        Some(wanted)
    }

    /// Is a raster still to come: asked for, waiting out the debounce, or a
    /// page turn waiting for its page? What the snapshot driver's `settle`
    /// waits on.
    #[cfg(test)]
    pub fn rendering(&self) -> bool {
        self.pending.is_some() || self.dirty_since.is_some() || self.switching.is_some()
    }

    /// When the app must next be awake for the debounce to fire.
    pub fn deadline(&self) -> Option<Instant> {
        self.dirty_since.map(|at| at + DEBOUNCE)
    }

    /// Move `delta` pages. Returns the render to dispatch first, if the target
    /// page has no texture yet — the page does **not** change until it does.
    pub fn step_page(&mut self, delta: i32, viewport: Vec2, scale: f32) -> PageStep {
        let count = self.page_count();
        if count <= 1 {
            return PageStep::None;
        }
        // Pages do not wrap. Files do (a folder is a carousel); a document has
        // a first page and a last page, and running off the end of one is how
        // you find that out.
        let target = (self.page as i64 + delta as i64).clamp(0, count as i64 - 1) as usize;
        if target == self.page {
            return PageStep::None;
        }
        let direction = if target > self.page { 1 } else { -1 };
        if self.cache.has(target) {
            self.commit_page(target);
            return PageStep::Switched(direction);
        }
        self.switching = Some((target, direction));
        let key = self.wanted(viewport, scale, target);
        if self.pending == Some(key) {
            return PageStep::Waiting;
        }
        // Turning to a page that failed before is a fresh ask, not a repeat of
        // the debounce's: the hand wants it now.
        if self.failed == Some(key) {
            self.failed = None;
        }
        self.pending = Some(key);
        PageStep::Render(key)
    }

    fn commit_page(&mut self, page: usize) {
        self.page = page;
        self.switching = None;
        self.current = self
            .cache
            .entries
            .iter()
            .find(|e| e.key.page == page && !e.stale)
            .map(|e| e.key);
        // The new page may be at the wrong density; the debounce will notice on
        // the next tick and fix it without a flash.
        self.dirty_since = None;
    }

    /// A finished raster. Returns the direction of a page switch it completes.
    pub fn accept(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        renderer: &mut egui_wgpu::Renderer,
        raster: &PageRaster,
    ) -> Option<i32> {
        let key = RenderKey {
            page: raster.page,
            width: raster.requested.0,
            height: raster.requested.1,
        };
        if self.pending == Some(key) {
            self.pending = None;
        }
        if self.failed == Some(key) {
            self.failed = None;
        }
        let protect = [self.page, raster.page];
        self.cache
            .insert(device, queue, renderer, key, raster, &protect);
        if raster.page == self.page {
            self.current = Some(key);
            self.first_page_drawn = true;
            return None;
        }
        match self.switching {
            Some((target, direction)) if target == raster.page => {
                self.commit_page(target);
                self.first_page_drawn = true;
                Some(direction)
            }
            _ => None,
        }
    }

    /// The file was read again under the view: take its new shape and keep
    /// the page on screen (clamped when the document got shorter). Its old
    /// raster stays up until the new one lands; every other page goes.
    pub fn reload(&mut self, info: VectorInfo, renderer: &mut egui_wgpu::Renderer) {
        let from = self.page;
        self.info = info;
        self.page = from.min(self.page_count().saturating_sub(1));
        self.cache.keep_stale(renderer, from, self.page);
        self.current = None;
        self.pending = None;
        self.failed = None;
        self.switching = None;
        self.dirty_since = None;
    }

    /// Free every page texture. Must run before the renderer does, and before
    /// anything still holding one of these ids draws again.
    pub fn clear(&mut self, renderer: &mut egui_wgpu::Renderer) {
        self.cache.clear(renderer);
        self.current = None;
        self.pending = None;
        self.failed = None;
        self.switching = None;
    }
}

/// Which neighboring page to draw next, given which ones are already drawn.
///
/// Pulled out of [`VectorView::prerender`] so the *choice* can be tested
/// without a GPU: the rest of that method is the conditions under which the
/// worker is free, and this is the one decision it makes.
///
/// Forward first, and `None` once both neighbors exist — a page that has been
/// rendered at any size is a page the swipe has something to draw.
fn next_neighbor(page: usize, count: usize, cached: impl Fn(usize) -> bool) -> Option<usize> {
    let after = (page + 1 < count).then_some(page + 1);
    let before = page.checked_sub(1);
    [after, before].into_iter().flatten().find(|p| !cached(*p))
}

/// What a page-navigation request turned into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageStep {
    /// Nowhere to go.
    None,
    /// The page changed immediately (its texture was cached); slide this way.
    Switched(i32),
    /// A render is needed first — the page has not changed yet.
    Render(RenderKey),
    /// Already waiting for exactly that render.
    Waiting,
}

#[cfg(test)]
mod tests {
    use super::*;
    use dlv_doc::DocKind;

    const VIEWPORT: Vec2 = Vec2 { x: 875.0, y: 600.0 };

    fn letter(pages: usize) -> VectorView {
        VectorView::new(
            PathBuf::from("/doc.pdf"),
            VectorInfo {
                kind: DocKind::Pdf,
                pages: vec![(612.0, 792.0); pages],
                fields: Vec::new(),
                links: Vec::new(),
                view_box: None,
                protected: false,
            },
        )
    }

    /// The debounce is a *reset*, not a delay: zooming continuously never
    /// fires, and the render happens 220 ms after the last change.
    #[test]
    fn a_continuous_zoom_renders_once_at_the_end() {
        let mut v = letter(1);
        let t0 = Instant::now();
        // The first tick wants the fitted size at density 1 and has never
        // rendered anything, so it fires after the debounce.
        assert!(v.tick(VIEWPORT, 1.0, t0).is_none());
        let first = v.tick(VIEWPORT, 1.0, t0 + DEBOUNCE).expect("first render");
        assert_eq!(first.page, 0);
        v.pending = None;
        v.current = Some(first);

        // Now zoom, one frame every 16 ms for a second: never fires.
        let mut scale = 1.0;
        for i in 1..60 {
            scale += 0.05;
            let at = t0 + Duration::from_millis(16 * i);
            assert!(
                v.tick(VIEWPORT, scale, at).is_none(),
                "fired mid-gesture at frame {i}"
            );
        }
        // Let go: 220 ms later, exactly one render, at ceil(scale) capped at 4.
        let settled = t0 + Duration::from_millis(16 * 59) + DEBOUNCE;
        let key = v
            .tick(VIEWPORT, scale, settled)
            .expect("render after the pause");
        assert_eq!(key.width, first.width * 4, "density should be the 4x cap");
        assert_eq!(key.height, first.height * 4);
        // And it does not fire again while it is in flight.
        assert!(v.tick(VIEWPORT, scale, settled + DEBOUNCE * 2).is_none());
    }

    /// The density drops back when the view zooms out — the recorded
    /// memory-over-monotonicity choice, asserted so it cannot silently change.
    #[test]
    fn density_is_not_monotonic() {
        let mut v = letter(1);
        let t0 = Instant::now();
        let base = v.wanted(VIEWPORT, 1.0, 0);
        v.current = Some(v.wanted(VIEWPORT, 3.0, 0));
        v.last_scale = 3.0;
        let key = v
            .tick(VIEWPORT, 1.0, t0)
            .or_else(|| v.tick(VIEWPORT, 1.0, t0 + DEBOUNCE))
            .expect("zooming out re-renders");
        assert_eq!(key, base, "density did not come back down");
    }

    /// Nothing is asked for when the page is already at the right size — the
    /// "skip if unchanged" half of §4.4.
    #[test]
    fn an_unchanged_density_asks_for_nothing() {
        let mut v = letter(1);
        let t0 = Instant::now();
        v.current = Some(v.wanted(VIEWPORT, 1.0, 0));
        for i in 0..40 {
            assert!(v
                .tick(VIEWPORT, 1.0, t0 + Duration::from_millis(50 * i))
                .is_none());
        }
        assert!(v.deadline().is_none());
    }

    #[test]
    fn page_navigation_waits_for_its_raster_and_clamps_at_the_ends() {
        let mut v = letter(3);
        let t0 = Instant::now();
        let _ = t0;
        match v.step_page(1, VIEWPORT, 1.0) {
            PageStep::Render(key) => assert_eq!(key.page, 1),
            other => panic!("{other:?}"),
        }
        // The page has *not* changed yet: the old one keeps drawing.
        assert_eq!(v.page, 0);
        // Asking again while it is in flight does not queue a second render.
        assert_eq!(v.step_page(1, VIEWPORT, 1.0), PageStep::Waiting);

        // Backwards from the first page, and forwards from the last, are no-ops.
        v.page = 0;
        v.switching = None;
        v.pending = None;
        assert_eq!(v.step_page(-1, VIEWPORT, 1.0), PageStep::None);
        v.page = 2;
        assert_eq!(v.step_page(1, VIEWPORT, 1.0), PageStep::None);
        // A single-page document never pages at all.
        let mut one = letter(1);
        assert_eq!(one.step_page(1, VIEWPORT, 1.0), PageStep::None);
    }

    /// A render that fails must not take the document with it: the answer
    /// never comes, and the wait for it is what every zoom and every page turn
    /// is queued behind.
    #[test]
    fn a_failed_render_does_not_soft_lock_the_document() {
        let mut v = letter(3);
        let t0 = Instant::now();
        assert!(v.tick(VIEWPORT, 1.0, t0).is_none());
        let key = v.tick(VIEWPORT, 1.0, t0 + DEBOUNCE).expect("first render");

        // It comes back as an error rather than a raster.
        v.failed();
        assert_eq!(v.pending, None, "still waiting on a render that failed");

        // The same broken render is not asked for again every debounce — that
        // is four requests a second at a file that cannot be read.
        let mut at = t0 + DEBOUNCE;
        for _ in 0..10 {
            at += DEBOUNCE;
            assert_eq!(v.tick(VIEWPORT, 1.0, at), None, "retried the same render");
        }

        // But a page turn still goes through, and asks for its own raster.
        match v.step_page(1, VIEWPORT, 1.0) {
            PageStep::Render(k) => assert_eq!(k.page, 1),
            other => panic!("{other:?}"),
        }
        v.failed();
        assert_eq!(v.switching, None, "a page turn left waiting on a failure");

        // And so does a zoom — a different size is a different render.
        let zoomed = v
            .tick(VIEWPORT, 2.0, at + DEBOUNCE)
            .or_else(|| v.tick(VIEWPORT, 2.0, at + DEBOUNCE * 2))
            .expect("zooming after a failure asks again");
        assert_ne!(zoomed, key);

        // Coming back to the size that failed asks again too: one broken
        // render is remembered, not a document that may never render.
        v.failed();
        assert!(v
            .tick(VIEWPORT, 1.0, at + DEBOUNCE * 3)
            .or_else(|| v.tick(VIEWPORT, 1.0, at + DEBOUNCE * 4))
            .is_some());
    }

    /// The neighbors are drawn **before** they are wanted, and only out of an
    /// idle worker: a swipe carries two pages, and a page with no texture
    /// cannot slide.
    #[test]
    fn the_pages_either_side_are_rendered_while_nothing_else_is() {
        let mut v = letter(5);
        v.page = 2;
        assert_eq!(v.neighbors(), (Some(1), Some(3)));

        // Nothing until the page on screen is showing what it wants: a zoom
        // always gets the worker first.
        assert_eq!(v.prerender(VIEWPORT, 1.0), None);
        v.current = Some(v.wanted(VIEWPORT, 1.0, 2));
        // Forward first — reading is forward.
        let next = v.prerender(VIEWPORT, 1.0).expect("the page after");
        assert_eq!(next.page, 3);
        assert_eq!(next, v.wanted(VIEWPORT, 1.0, 3), "at the page's own size");
        // …and it is not asked for twice while it is in flight.
        v.requested(next);
        assert_eq!(v.prerender(VIEWPORT, 1.0), None);
        // Nor while a page turn is waiting for its own raster.
        v.pending = None;
        v.switching = Some((3, 1));
        assert_eq!(v.prerender(VIEWPORT, 1.0), None);
        v.switching = None;
        // Nor while the debounce is still counting.
        v.dirty_since = Some(Instant::now());
        assert_eq!(v.prerender(VIEWPORT, 1.0), None);
        v.dirty_since = None;

        // With one drawn the other is next, and with both there is nothing
        // left to do — the choice itself, without a GPU to hold a texture.
        assert_eq!(next_neighbor(2, 5, |_| false), Some(3));
        assert_eq!(next_neighbor(2, 5, |p| p == 3), Some(1));
        assert_eq!(next_neighbor(2, 5, |p| p == 1 || p == 3), None);
        // The ends of the document have one neighbor, not two.
        assert_eq!(next_neighbor(0, 5, |_| false), Some(1));
        assert_eq!(next_neighbor(0, 5, |p| p == 1), None);
        assert_eq!(next_neighbor(4, 5, |_| false), Some(3));
        assert_eq!(next_neighbor(0, 1, |_| false), None);

        // A page that has never been rendered has no texture to peek at, and
        // peeking does not count as a use — a neighbor must never outrank the
        // page being read.
        let clock = v.cache.clock;
        assert!(v.peek(3).is_none());
        assert_eq!(v.cache.clock, clock, "a peek counted as a use");
        v.page = 0;
        assert_eq!(v.neighbors(), (None, Some(1)));
        v.page = 4;
        assert_eq!(v.neighbors(), (Some(3), None));
    }

    /// The nominal size is what the view transform sees, and it is the same at
    /// every density — the reason a swap cannot move the picture.
    #[test]
    fn the_content_size_does_not_depend_on_the_density() {
        let v = letter(1);
        assert_eq!(v.nominal(), (816, 1056));
        let one = v.wanted(VIEWPORT, 1.0, 0);
        let three = v.wanted(VIEWPORT, 2.5, 0);
        assert_eq!((three.width, three.height), (one.width * 3, one.height * 3));
        assert_eq!(v.nominal(), (816, 1056), "nominal moved with density");
    }
}
