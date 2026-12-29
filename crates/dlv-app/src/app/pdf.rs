//! PDF pages, forms and links: page stepping and the page-number control,
//! form fields being focused and answered, and links being hovered, pressed
//! and opened.

use std::time::Instant;

use dlv_doc::Orientation;

use crate::fileops;
use crate::gesture;
use crate::rerender::PageStep;
use crate::ui;

use super::{page_texture, App, Texture};

/// A press on the page number, from the moment it went down — the same shape
/// [`DurationScrub`] has, and for the same reason: one press means either a
/// scrub or a click that opens the field, and `moved` is which it turned out
/// to be.
pub(super) struct PageScrub {
    from_x: f32,
    from_page: usize,
    moved: bool,
}

/// The page number, being typed into.
pub(super) struct PageField {
    pub(super) text: String,
    /// Take focus on the first frame, as every other field here does.
    fresh: bool,
    /// The page to come back to if it is dismissed with Esc.
    was: usize,
}

/// A form field being typed into (§6 M8) — the fifth `TextEdit` in the app,
/// and the first that belongs to the *document* rather than to the app or to a
/// session: it is a hole the page's author left, and it opens in **view mode**,
/// where a form is read and answered.
pub(super) struct FieldEntry {
    page: usize,
    /// The widget's index in its page's annotation list — a field's identity,
    /// for the reason `dlv_doc::form::Field` gives.
    pub(super) index: usize,
    pub(super) text: String,
    /// Take focus on the first frame, as every other field here does.
    fresh: bool,
}

/// A press that landed on a form field and has not been released.
///
/// It does **not** claim the pointer: a drag on a page is a pan wherever it
/// starts, including on a field, so the press is only remembered and the
/// gesture machine goes on reading it. What decides between them is the
/// distance traveled by the time the button comes up — the gesture machine's
/// own commit threshold, borrowed rather than reinvented so a press cannot
/// become a pan and a fill at once.
pub(super) struct FieldPress {
    /// Index into the placed fields of the page it went down on.
    pub(super) which: usize,
    from: egui::Pos2,
}

/// The same press, on one of the document's links.
///
/// A separate type from [`FieldPress`] and not a shared one, because the two
/// index different lists: a form has its fields and a page has its links, and
/// a press remembered as "number three" has to know which three it meant. The
/// bargain either one strikes with the pointer is identical, and written down
/// above.
pub(super) struct LinkPress {
    /// Index into the placed links of the page it went down on.
    pub(super) which: usize,
    from: egui::Pos2,
}

/// What a toast calls a link: the host for a web address, the address itself
/// for a `mailto:`.
///
/// The path is left off on purpose, and not only for width. A toast is
/// answering "where did that just go", and the answer to that is a *site*; the
/// whole URL was on the hint the pointer was sitting over a moment before, and
/// a long path is the half of a URL somebody would hide a convincing-looking
/// host in.
fn link_host(uri: &str) -> &str {
    match uri.split_once("//") {
        Some((_, rest)) => rest.split(['/', '?', '#']).next().unwrap_or(rest),
        // No authority to take — `mailto:`, whose whole point is the address.
        None => uri.split_once(':').map(|(_, rest)| rest).unwrap_or(uri),
    }
}

impl App {
    /// Turn `delta` pages. The page does **not** change until its raster
    /// exists (§4.4): the current page keeps drawing, so a page turn can be
    /// slow but is never blank.
    ///
    /// `slide` says whether the turn is a *journey*. A committed swipe is —
    /// the hand was already carrying the page across the window and the
    /// transition is the rest of that motion — so it slides. A key, a typed
    /// number and a drag on the page number are not: they name a page, and the
    /// answer to "show me page 12" is page 12, at once. That is the same rule
    /// `←`/`→` between files have always followed.
    pub(super) fn page_step(&mut self, delta: i32, input: &gesture::Input, slide: bool) {
        if delta == 0 {
            return;
        }
        let viewport = self.viewport_px(input);
        let scale = self.gestures.view().scale;
        let Some(view) = &mut self.vector else { return };
        let path = view.path.clone();
        match view.step_page(delta, viewport, scale) {
            PageStep::Render(key) => {
                self.page_turn_slides = slide;
                self.library
                    .render_page(&path, key.page, key.width, key.height);
            }
            PageStep::Switched(direction) if slide => {
                self.gestures.start_page_slide(direction, input, input.now);
            }
            PageStep::Switched(direction) => self.gestures.land_on_page(direction, input),
            PageStep::None | PageStep::Waiting => {}
        }
    }

    pub(super) fn tick_vector(&mut self, input: &gesture::Input) {
        if self.vector.is_none() {
            self.gestures.set_pages(None);
            self.page_jump = None;
            return;
        }
        // A page that was typed into the number field, landing one frame after
        // the widget committed it (`draw_page_field`).
        if let Some(to) = self.page_jump.take() {
            self.jump_to_page(to, input);
        }
        match self.page_turned.take() {
            Some((direction, true)) => self.gestures.start_page_slide(direction, input, input.now),
            Some((direction, false)) => self.gestures.land_on_page(direction, input),
            None => {}
        }
        let viewport = self.viewport_px(input);
        let scale = self.gestures.view().scale;
        let (request, texture, pages) = {
            let Some(view) = &mut self.vector else { return };
            (
                view.tick(viewport, scale, input.now)
                    .map(|key| (view.path.clone(), key)),
                view.texture(),
                (view.page, view.page_count()),
            )
        };
        if let Some((path, key)) = request {
            self.library
                .render_page(&path, key.page, key.width, key.height);
        } else {
            // Nothing the page on screen needs: spend the idle worker on the
            // pages either side of it, so a swipe has something to slide
            // (`VectorView::prerender`).
            let ahead = {
                let Some(view) = &self.vector else { return };
                view.prerender(viewport, scale)
                    .map(|key| (view.path.clone(), key))
            };
            if let Some((path, key)) = ahead {
                if let Some(view) = &mut self.vector {
                    view.requested(key);
                }
                self.library
                    .render_page(&path, key.page, key.width, key.height);
            }
        }
        if let Some(tex) = texture {
            self.image = Some(Texture {
                _handle: None,
                id: tex.id,
                size: tex.size,
                orientation: tex.orientation,
                user: Orientation::Normal,
            });
        }
        // The pages above and below, for the swipe to carry along with the one
        // in hand. Restated every frame off the cache: a neighbor that has
        // not been rasterized yet is simply absent, and the strip is one page
        // wide until it arrives.
        self.page_above = None;
        self.page_below = None;
        if let Some(view) = &self.vector {
            let (before, after) = view.neighbors();
            self.page_above = before.and_then(|p| view.peek(p)).map(page_texture);
            self.page_below = after.and_then(|p| view.peek(p)).map(page_texture);
        }
        self.gestures.set_pages(Some(pages));
    }

    /// Free every page texture and forget the document — before the renderer
    /// goes, and before anything still holding one of those ids draws again.
    pub(super) fn close_vector(&mut self) {
        let Some(mut view) = self.vector.take() else {
            return;
        };
        if let Some((_, _, renderer)) = self.gpu() {
            view.clear(renderer);
        }
        self.pending_pages.clear();
        self.page_turned = None;
        self.page_jump = None;
        // The text and the selection belong to the document. A search stays
        // up and runs again on the next one (`tick_text`).
        self.page_text.forget();
        // The neighbors' ids have just been freed with the rest of the cache;
        // nothing may go on holding one.
        self.page_above = None;
        self.page_below = None;
        // The id `image` (and any outgoing slide) is holding has just been
        // freed — the same trap `after_file_change` avoids for video frames.
        if self.image.as_ref().is_some_and(|t| t._handle.is_none()) {
            self.image = None;
        }
        if self.outgoing.as_ref().is_some_and(|t| t._handle.is_none()) {
            self.outgoing = None;
        }
    }

    /// Pointer work that belongs to the transport: keeping the strip awake,
    /// and the click/drag seek on the trim strip, position bar and waveform.
    ///
    /// A press decides ownership once: landing on a scrubber claims the
    /// pointer for the whole drag (the Carousel skips its swipe capture for
    /// the Video's slider subtree in exactly the same way), and the claim is
    /// what the return value reports — while it holds, the gesture layer must
    /// not see the pointer at all.
    /// Which page of the open document is showing, and how many there are.
    /// `None` when there is no document — or when it is one page, which has no
    /// page control and never had a page caption either.
    pub(super) fn pages(&self) -> Option<(usize, usize)> {
        let view = self.vector.as_ref()?;
        let count = view.page_count();
        (count > 1).then_some((view.page, count))
    }

    /// Close the page field, jumping to what was typed if it is a page. Garbage
    /// — and Esc — put the page you were on back, which is the rule the
    /// duration number set: half a number is worth nothing, and a field that
    /// guesses turns to a page nobody asked for.
    pub(super) fn close_page_field(&mut self, keep: bool) -> Option<usize> {
        let field = self.page_field.take()?;
        let count = self.vector.as_ref()?.page_count();
        if !keep {
            return None;
        }
        ui::pagejump::parse(&field.text, count).filter(|to| *to != field.was)
    }

    /// The page number's share of the pointer (§6 M7). Returns true when it
    /// took the drag, so nothing below it also gets one.
    ///
    /// One press means two things, told apart by whether it **moves** — the
    /// shape the editbar's duration number and the toolbar's press-versus-hold
    /// both use, with distance standing in for time. A press that travels is a
    /// scrub; one that does not is a click, and a click on a number means "let
    /// me type one".
    pub(super) fn page_pointer(
        &mut self,
        area: egui::Rect,
        input: &gesture::Input,
        scripted: Option<crate::edit::Pointer>,
    ) -> bool {
        self.page_hot = false;
        let Some((page, count)) = self.pages() else {
            self.page_scrub = None;
            self.page_field = None;
            return false;
        };
        let pointer = scripted.unwrap_or(crate::edit::Pointer {
            pos: input
                .pointer
                .map(|p| area.center() + egui::vec2(p.x, p.y))
                .or(self.synth_rest),
            down: input.pointer_down,
            pressed: input.pointer_pressed,
            released: input.pointer_released,
            double: input.pointer_double,
            shift: input.shift,
        });
        let control = self
            .egui_ctx()
            .map(|ctx| ctx.layer_painter(egui::LayerId::background()))
            .and_then(|painter| ui::pagejump::layout(&painter, area, page, count));
        if std::env::var_os("DLV_DEBUG_FIELDS").is_some() {
            // The page number is a target a script has to be able to aim at,
            // and the window it sits in is whatever size the compositor felt
            // like: the same reason §8's form fields log their rectangles.
            // …and the offset the pair of pages is drawn at, because a page
            // turn is over in a quarter of a second and the thing worth
            // checking about it — that it carries on from where the hand let
            // go rather than starting again from the edge — is a *number* long
            // before it is a picture a shot could catch.
            log::info!(
                "page control: area={area:?} rect={control:?} pointer={:?} offset={:.1}",
                pointer.pos,
                self.gestures.page_offset(input.now)
            );
        }
        let Some(pos) = pointer.pos else {
            return false;
        };
        let over = control.is_some_and(|r| r.contains(pos));
        self.page_hot = over || self.page_scrub.is_some();
        if over || self.page_scrub.is_some() {
            self.cursor = Some(match self.page_field.is_some() {
                true => egui::CursorIcon::Text,
                // The double arrow that says "drag me sideways" — the cursor a
                // scrubbable number is recognized by.
                false => egui::CursorIcon::ResizeHorizontal,
            });
        }
        // A press anywhere else lands what is in the field, the same way
        // clicking off the annotation field does.
        if pointer.pressed && !over && self.page_field.is_some() {
            if let Some(to) = self.close_page_field(true) {
                self.jump_to_page(to, input);
            }
        }
        if pointer.pressed && over && self.page_field.is_none() {
            self.page_scrub = Some(PageScrub {
                from_x: pos.x,
                from_page: page,
                moved: false,
            });
        }
        if let Some(scrub) = &mut self.page_scrub {
            if pointer.down {
                let dx = pos.x - scrub.from_x;
                if dx.abs() >= ui::pagejump::SCRUB_THRESHOLD {
                    scrub.moved = true;
                }
                if scrub.moved {
                    // Computed from where the press went down, so a scrub out
                    // and back lands on the page it started on.
                    let to = ui::pagejump::scrubbed(scrub.from_page, dx, count);
                    self.jump_to_page(to, input);
                }
            }
            if pointer.released {
                if let Some(scrub) = self.page_scrub.take() {
                    if !scrub.moved && over {
                        self.page_field = Some(PageField {
                            text: (page + 1).to_string(),
                            fresh: true,
                            was: page,
                        });
                    }
                }
            }
            return true;
        }
        over
    }

    /// Turn to `page`, however far away it is — the scrub and the typed number
    /// both go through the page machinery rather than around it, so a jump
    /// still renders before it switches and is still never blank.
    ///
    /// It does **not** slide. A number that was named is a place, not a
    /// journey; and a scrub names sixty of them in a second, each of which
    /// would otherwise start a 240 ms transition the next one interrupts.
    pub(super) fn jump_to_page(&mut self, page: usize, input: &gesture::Input) {
        let Some(view) = &self.vector else { return };
        let delta = page as i32 - view.page as i32;
        if delta != 0 {
            self.page_step(delta, input, false);
        }
    }

    /// The form's share of the pointer (§6 M8) — hover, click and the combo
    /// list.
    ///
    /// **It does not claim the press**, and that is the design. A drag on a
    /// page is a pan wherever it starts, so the gesture machine goes on reading
    /// every press this one also sees; what tells a fill from a pan is how far
    /// the pointer had traveled by the time the button came up, against
    /// [`gesture::DRAG_THRESHOLD`] — the machine's own commit distance, so the
    /// two can never disagree about which gesture happened. The only presses it
    /// does take are the ones on an open combo list, which is a thing on top of
    /// the page rather than part of it.
    ///
    /// Returns true when it swallowed the press.
    pub(super) fn form_pointer(
        &mut self,
        area: egui::Rect,
        input: &gesture::Input,
        scripted: Option<crate::edit::Pointer>,
    ) -> bool {
        self.field_hot = None;
        if self.edit_mode || self.vector.is_none() {
            // Edit mode is for marking a document *up*; a form is answered
            // where it is read. Leaving the fields alone there also means the
            // annotation layer's press is never two presses. Whatever was being
            // typed is **landed** on the way out, the same as clicking away
            // from it: leaving one surface for another is not a way of saying
            // "forget that", which is what Esc is for.
            self.field_press = None;
            self.close_field(true);
            self.field_choices = None;
            return false;
        }
        // **A page turn lands whatever is open.** The editor sits over a box on
        // one page, and the page under it has gone; the answer typed into it is
        // still an answer, so it is committed rather than thrown away. Restated
        // every frame from the view, the rule `EditState::page` follows.
        let on_page = self.vector.as_ref().map(|v| v.page);
        if self
            .field_entry
            .as_ref()
            .is_some_and(|e| Some(e.page) != on_page)
        {
            self.close_field(true);
        }
        if self
            .field_choices
            .as_ref()
            .is_some_and(|c| Some(c.page) != on_page)
        {
            // …and the same for the rows of a list somebody was still turning:
            // a page turn lands what is open rather than dropping it.
            self.close_choices(true);
        }
        let pointer = scripted.unwrap_or(crate::edit::Pointer {
            pos: input
                .pointer
                .map(|p| area.center() + egui::vec2(p.x, p.y))
                .or(self.synth_rest),
            down: input.pointer_down,
            pressed: input.pointer_pressed,
            released: input.pointer_released,
            double: input.pointer_double,
            shift: input.shift,
        });
        let Some(pos) = pointer.pos else { return false };
        let Some(mapping) = self.field_mapping(area, input.now) else {
            return false;
        };
        let (page, spots) = {
            let Some(view) = &self.vector else {
                return false;
            };
            (
                view.page,
                ui::formfill::spots(&mapping, view.info.fields_on(view.page)),
            )
        };

        // ── The open list is on top of everything, including the page ───────
        if self.field_choices.is_some() {
            let Some(painter) = self
                .egui_ctx()
                .map(|ctx| ctx.layer_painter(egui::LayerId::background()))
            else {
                return false;
            };
            let Some(menu) = &mut self.field_choices else {
                return false;
            };
            let layout = ui::formfill::choice_layout(&painter, area, menu);
            menu.hot = ui::formfill::choice_hit(&layout, pos);
            if menu.hot.is_some() {
                self.cursor = Some(egui::CursorIcon::PointingHand);
            }
            if pointer.pressed {
                menu.pressed = menu.hot;
            }
            if pointer.released {
                let (chosen, on, multi) = (menu.pressed.take(), menu.hot, menu.multi);
                let clicked = match (chosen, on) {
                    (Some(a), Some(b)) if a == b => Some(a),
                    _ => None,
                };
                // **A multi-select list stays up while it is being answered.**
                // A row is turned on the way a checkbox is, and the set is
                // what the field holds — so it lands when the list closes
                // (`close_choices`, from Enter and from a click away) rather
                // than on the click that turned the last row.
                if multi {
                    match clicked {
                        Some(a) => match menu.selected.iter().position(|s| *s == a) {
                            Some(at) => {
                                menu.selected.remove(at);
                            }
                            None => {
                                menu.selected.push(a);
                                // The author's order, which is the order the
                                // rows are shown in and the order they are
                                // written back in.
                                menu.selected.sort_unstable();
                            }
                        },
                        // A release off the list is a click away from it.
                        None if on.is_none() => self.close_choices(true),
                        None => {}
                    }
                    return true;
                }
                let (page, index) = (menu.page, menu.index);
                self.field_choices = None;
                if let Some(a) = clicked {
                    self.answer(page, index, dlv_doc::edit::FillValue::Choice(a));
                }
                return true;
            }
            // A press anywhere else puts the list away — without choosing for a
            // combo, and landing the set for a multi-select list, which is what
            // clicking off each of them means everywhere.
            if pointer.pressed && menu.hot.is_none() {
                self.close_choices(true);
            }
            return true;
        }

        // ── The page's own fields ───────────────────────────────────────────
        // Where the fields landed, on demand (§8). A scripted `drag=` is aimed
        // in egui's own space, which is neither the window's logical size nor
        // the framebuffer's, so the only honest way to click a field from a
        // script is to read its rectangle out of a live session first. Every
        // milestone since M5 has rediscovered this; now it is a switch.
        if std::env::var_os("DLV_DEBUG_FIELDS").is_some() {
            log::info!("form fields: area={area:?} pointer={pos:?} {spots:?}");
        }
        let over = ui::formfill::hit(&spots, pos);
        self.field_hot = over;
        if let Some(spot) = over.and_then(|i| spots.get(i)) {
            self.cursor = Some(match spot.kind.is_toggle() {
                // A box you press wears the hand; a line you type into wears
                // the caret. The cursor is the only thing that says a field is
                // there before you click it.
                true => egui::CursorIcon::PointingHand,
                false => egui::CursorIcon::Text,
            });
        }
        if pointer.pressed {
            // A press away from the open editor lands what is in it, the same
            // way clicking off the page number and the annotation field do.
            let elsewhere = self
                .field_entry
                .as_ref()
                .is_some_and(|e| Some(e.index) != over.and_then(|i| spots.get(i)).map(|s| s.index));
            if elsewhere {
                self.close_field(true);
            }
            self.field_press = over.map(|which| FieldPress { which, from: pos });
        }
        if pointer.released {
            if let Some(press) = self.field_press.take() {
                let moved = (pos - press.from).length() >= gesture::DRAG_THRESHOLD;
                if !moved && Some(press.which) == over {
                    if let Some(spot) = spots.get(press.which).copied() {
                        self.open_field(page, spot);
                        return true;
                    }
                }
            }
        }
        false
    }

    /// The links' share of the pointer — the hover, and the click that follows
    /// one ([`ui::links`]).
    ///
    /// The same bargain [`App::form_pointer`] strikes, deliberately restated
    /// rather than shared: **it does not claim the press**, because a drag on a
    /// page is a pan wherever it starts, and what tells a click from a pan is
    /// how far the pointer had traveled by the time the button came up
    /// ([`gesture::DRAG_THRESHOLD`], the machine's own commit distance). A page
    /// dragged across the window under a link does not open it.
    ///
    /// **The fields go first.** `taken` is what the page number and the form
    /// already did with this pointer, and it stands the layer down without
    /// standing it *out*: the hover is cleared either way, so a hint cannot be
    /// left lit under something that has claimed the pointer since.
    ///
    /// Returns true when a link was followed.
    pub(super) fn link_pointer(
        &mut self,
        area: egui::Rect,
        input: &gesture::Input,
        scripted: Option<crate::edit::Pointer>,
        taken: bool,
    ) -> bool {
        self.link_hot = None;
        // Edit mode is for marking a document *up*, and a link followed from
        // under a drawing tool would take the marks off screen mid-stroke. An
        // open choice list is a thing on top of the page, and the page is not
        // reachable through it.
        if taken || self.edit_mode || self.vector.is_none() || self.field_choices.is_some() {
            self.link_press = None;
            return false;
        }
        // A field the pointer is already on has claimed this rectangle. It is
        // read from `field_hot` rather than by hit-testing the fields a second
        // time, so the two can never disagree about which is on top.
        if self.field_hot.is_some() || self.field_entry.is_some() {
            self.link_press = None;
            return false;
        }
        let pointer = scripted.unwrap_or(crate::edit::Pointer {
            pos: input
                .pointer
                .map(|p| area.center() + egui::vec2(p.x, p.y))
                .or(self.synth_rest),
            down: input.pointer_down,
            pressed: input.pointer_pressed,
            released: input.pointer_released,
            double: input.pointer_double,
            shift: input.shift,
        });
        let Some(pos) = pointer.pos else { return false };
        let Some(mapping) = self.field_mapping(area, input.now) else {
            return false;
        };
        let (page, spots) = {
            let Some(view) = &self.vector else {
                return false;
            };
            (
                view.page,
                ui::links::spots(&mapping, view.info.links_on(view.page)),
            )
        };
        // Where the links landed, on demand — `DLV_DEBUG_FIELDS`' switch, for
        // the reason that one exists (§8): a scripted `drag=` is aimed in
        // egui's own space, so the only honest way to click a link from a
        // script is to read its rectangle out of a live session first.
        if std::env::var_os("DLV_DEBUG_LINKS").is_some() {
            log::info!("links: area={area:?} pointer={pos:?} {spots:?}");
        }
        let over = ui::links::hit(&spots, pos);
        self.link_hot = over;
        if over.is_some() {
            // The hand, for both kinds: a link is pressed, never typed into.
            self.cursor = Some(egui::CursorIcon::PointingHand);
        }
        if pointer.pressed {
            self.link_press = over.map(|which| LinkPress { which, from: pos });
        }
        if pointer.released {
            if let Some(press) = self.link_press.take() {
                let moved = (pos - press.from).length() >= gesture::DRAG_THRESHOLD;
                // Up on the same link it went down on, having stayed put — the
                // definition of a click everywhere else in the app.
                if !moved && Some(press.which) == over {
                    if let Some(spot) = spots.get(press.which).copied() {
                        self.follow_link(page, spot.index, input);
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Go wherever the link that was just clicked goes.
    ///
    /// A page jump takes the **page machinery** rather than the page index —
    /// `jump_to_page` is the same door the typed number and the scrub come
    /// through, so a link lands on a page that has already rendered and the
    /// view never blinks.
    fn follow_link(&mut self, page: usize, index: usize, input: &gesture::Input) {
        let Some(target) = self
            .vector
            .as_ref()
            .and_then(|v| v.info.links_on(page).find(|l| l.index == index))
            .map(|l| l.target.clone())
        else {
            return;
        };
        match target {
            dlv_doc::link::Target::Page(to) => self.jump_to_page(to, input),
            dlv_doc::link::Target::Uri(uri) => self.open_link(&uri),
        }
    }

    /// Hand a link's URI to the desktop, if it is one of the three the viewer
    /// will hand over (`fileops::openable_uri`).
    ///
    /// **The refusal is spoken.** A click that quietly did nothing would read
    /// as a viewer that is broken rather than one that has declined, and the
    /// links this catches — a `file://` into the reader's home, a scheme with
    /// a program behind it — are exactly the ones somebody should be told
    /// about.
    ///
    /// Opening runs on a thread for `reveal_file`'s reason: starting a browser
    /// is a second or two of somebody else's process, and the event loop is
    /// not going to wait for it.
    fn open_link(&mut self, uri: &str) {
        if !fileops::openable_uri(uri) {
            log::info!("link: declined {uri}");
            self.toasts
                .notify("That link does not go anywhere this viewer opens", true);
            return;
        }
        // Said out loud because nothing else on screen changes: the window the
        // browser is about to put up is not this app's, and it can be seconds
        // away. By **host**, not by URL: a toast is as wide as its message and
        // a link with a hundred characters of query string on it would be a
        // notice wider than the window.
        self.toasts
            .notify(format!("Opening {}", link_host(uri)), false);
        let uri = uri.to_string();
        std::thread::spawn(move || {
            if let Err(e) = fileops::open_uri(&uri) {
                log::warn!("open link: {e}");
            }
        });
    }

    /// Answer the field that was just clicked — by opening an editor over it,
    /// by turning it over, or by offering the author's list.
    fn open_field(&mut self, page: usize, spot: ui::formfill::Spot) {
        use dlv_doc::edit::FillValue;
        use dlv_doc::form::FieldKind;
        // A protected PDF is read and printed, not filled in.
        if self.refuse_protected() {
            return;
        }
        let Some(field) = self
            .vector
            .as_ref()
            .and_then(|v| v.info.fields_on(page).find(|f| f.index == spot.index))
            .cloned()
        else {
            return;
        };
        let field = &field;
        match field.kind {
            FieldKind::Text => {
                // Primed with whatever the field holds — the document's own
                // answer if it has one, and the unsaved one over the top of it
                // if somebody has already typed here.
                let text = match self
                    .edit
                    .as_ref()
                    .and_then(|s| s.doc.fill_for(page, field.index))
                {
                    Some(FillValue::Text(t)) => t.clone(),
                    _ => field.value.clone(),
                };
                self.field_choices = None;
                self.field_entry = Some(FieldEntry {
                    page,
                    index: field.index,
                    text,
                    fresh: true,
                });
            }
            FieldKind::Checkbox => {
                let on = self.field_state(page, field);
                self.answer(page, field.index, FillValue::Toggle(!on));
            }
            // **A radio button is only ever pressed**, never un-pressed: a
            // group with nothing chosen is a state a form can hold and nobody
            // means to reach by clicking the answer they just gave.
            FieldKind::Radio => self.answer(page, field.index, FillValue::Toggle(true)),
            // Both kinds of choice field are answered from one list: the
            // author's options, offered where the pointer is. A list box shows
            // its options on the page as well, and the list over the top of
            // them is still where they are *chosen* — a row you can only pick
            // by hitting a few points of the widget would be a form that
            // answered differently depending on how steady your hand was.
            FieldKind::Combo | FieldKind::List => {
                self.close_field(true);
                let unsaved = self
                    .edit
                    .as_ref()
                    .and_then(|s| s.doc.fill_for(page, field.index));
                let selected = match unsaved {
                    Some(FillValue::Choice(i)) => vec![*i],
                    Some(FillValue::Choices(list)) => list.clone(),
                    // Nothing unsaved, so the file's own answer: a list box
                    // says which of its rows are on, and a combo only says
                    // what it holds — the option carrying those words is the
                    // one that is chosen.
                    _ => match field.kind {
                        FieldKind::List => field.selected.clone(),
                        _ => field
                            .options
                            .iter()
                            .position(|o| *o == field.value)
                            .into_iter()
                            .collect(),
                    },
                };
                self.field_choices = Some(ui::formfill::Choices {
                    page,
                    index: field.index,
                    options: field.options.clone(),
                    selected,
                    multi: field.kind == FieldKind::List && field.multiselect,
                    anchor: spot.rect,
                    hot: None,
                    pressed: None,
                });
            }
            FieldKind::Other => {}
        }
    }

    /// Is this button on right now — the unsaved answer if there is one, and
    /// the file's own state otherwise.
    fn field_state(&self, page: usize, field: &dlv_doc::form::Field) -> bool {
        match self
            .edit
            .as_ref()
            .and_then(|s| s.doc.fill_for(page, field.index))
        {
            Some(dlv_doc::edit::FillValue::Toggle(on)) => *on,
            _ => field.checked,
        }
    }

    /// Record an answer, opening a save session for the file if there is not
    /// one — a fill is an edit like any other (§6 M8), so it goes on the undo
    /// stack, it makes the document dirty, and `s` writes it.
    pub(super) fn answer(&mut self, page: usize, index: usize, value: dlv_doc::edit::FillValue) {
        if self.refuse_protected() {
            return;
        }
        self.ensure_save_session();
        let Some(state) = &mut self.edit else { return };
        // Answering the same field the same way twice is not an edit, and must
        // not cost an undo step that puts nothing back — the rule retyping an
        // annotation already follows.
        if state.doc.fill_for(page, index) == Some(&value) {
            return;
        }
        state.checkpoint();
        state.doc.set_fill(page, index, value);
    }

    /// Put the open option list away, landing a multi-select list box's set of
    /// rows when `keep`.
    ///
    /// The same bargain [`Self::close_field`] strikes over typed text, for the
    /// same reason: Enter and a click away keep the answer, Esc throws it away,
    /// and a field that already holds one is better off with the old answer
    /// than with half of a new one. A combo box has nothing to land — its
    /// answer went in on the click that chose it — so `keep` says nothing about
    /// one.
    pub(super) fn close_choices(&mut self, keep: bool) {
        let Some(menu) = self.field_choices.take() else {
            return;
        };
        if !keep || !menu.multi {
            return;
        }
        self.answer(
            menu.page,
            menu.index,
            dlv_doc::edit::FillValue::Choices(menu.selected),
        );
    }

    /// Close the field editor, landing what was typed when `keep` — which is
    /// Enter and a click away, exactly as the annotation field has it. Esc is
    /// the one that throws it away, because a form field already holds an
    /// answer and half of a new one is worse than the old one.
    pub(super) fn close_field(&mut self, keep: bool) {
        let Some(entry) = self.field_entry.take() else {
            return;
        };
        if !keep {
            return;
        }
        self.answer(
            entry.page,
            entry.index,
            dlv_doc::edit::FillValue::Text(entry.text),
        );
    }

    /// The page number, being typed into.
    ///
    /// The third field of this shape in the app — the strip paints the plate
    /// and the accent border (`ui::pagejump::draw`) and this puts the digits
    /// and the caret inside it. Enter jumps, **Esc puts the page back**: like
    /// the duration number and unlike the text annotation, half a page number
    /// is worth nothing and the page you were on is still there to return to.
    pub(super) fn draw_page_field(&mut self, ui: &mut egui::Ui, area: egui::Rect) {
        let Some((page, count)) = self.pages() else {
            self.page_field = None;
            return;
        };
        if self.page_field.is_none() {
            return;
        }
        let rect = {
            let painter = ui.painter().clone();
            match ui::pagejump::layout(&painter, area, page, count) {
                Some(r) => r,
                None => return,
            }
        };
        let typed = {
            let Some(field) = &mut self.page_field else {
                return;
            };
            ui::pagejump::field(ui, rect, &mut field.text, &mut field.fresh)
        };
        match typed {
            ui::pagejump::Typed::Open => {}
            ui::pagejump::Typed::Cancel => {
                self.close_page_field(false);
            }
            // **The number has to leave the widget.** Closing the field parses
            // it and hands back the page it means, and dropping that answer on
            // the floor is exactly what made a typed page do nothing at all
            // while a drag on the same control worked. The jump itself needs
            // the frame's `Input`, which a `Ui` does not carry, so it is
            // remembered here and made by `tick_vector` on the next frame.
            ui::pagejump::Typed::Commit => self.page_jump = self.close_page_field(true),
        }
    }

    /// A form field, being typed into (§6 M8).
    ///
    /// The **fifth** `TextEdit` in the app and the fourth to wear the clothes
    /// the text annotation cut: a dark plate and an accent border, painted here
    /// so that the widget puts only the letters and the caret inside them. It
    /// sits exactly over the field's own box, at the size the answer will be
    /// written at, so what is typed is already the shape of what is saved.
    ///
    /// **Enter commits, Esc cancels** — the page number's rule rather than the
    /// annotation's, because a form field already holds an answer and half of a
    /// new one is worse than the old one. A **multi-line** field takes the
    /// newline instead, so the key that lands it is `Ctrl`+`Enter`; clicking
    /// away commits either kind.
    pub(super) fn draw_field_editor(&mut self, ui: &mut egui::Ui, area: egui::Rect, now: Instant) {
        if self.field_entry.is_none() {
            return;
        }
        let Some(mapping) = self.field_mapping(area, now) else {
            self.field_entry = None;
            return;
        };
        // Read out of the document first, so the borrow is over before the
        // field itself is borrowed mutably below.
        let Some((rect, size, multiline)) = self.field_entry.as_ref().and_then(|entry| {
            let field = self
                .vector
                .as_ref()?
                .info
                .fields_on(entry.page)
                .find(|f| f.index == entry.index)?;
            Some((
                mapping.rect_to_screen(field.rect),
                ui::formfill::type_size(field, mapping.scale()),
                field.multiline,
            ))
        }) else {
            // The page turned under an open editor, or the document was
            // reloaded: there is nothing to land it in.
            self.field_entry = None;
            return;
        };
        let painter = ui.painter().clone();
        painter.rect_filled(rect, egui::CornerRadius::same(3), ui::FIELD_PLATE);
        painter.rect_stroke(
            rect,
            egui::CornerRadius::same(3),
            egui::Stroke::new(1.5, ui::ACCENT),
            egui::StrokeKind::Middle,
        );
        let Some(entry) = &mut self.field_entry else {
            return;
        };
        let inner = rect.shrink(3.0);
        let response = match multiline {
            true => ui.put(
                inner,
                egui::TextEdit::multiline(&mut entry.text)
                    .font(egui::FontId::proportional(size))
                    .margin(egui::Margin::ZERO)
                    .frame(egui::Frame::NONE)
                    .desired_width(f32::INFINITY),
            ),
            false => ui.put(
                inner,
                egui::TextEdit::singleline(&mut entry.text)
                    .font(egui::FontId::proportional(size))
                    .vertical_align(egui::Align::Center)
                    .margin(egui::Margin::ZERO)
                    .frame(egui::Frame::NONE)
                    .desired_width(f32::INFINITY),
            ),
        };
        if entry.fresh {
            entry.fresh = false;
            response.request_focus();
            // Opened with the caret at the end of what is there, not with the
            // whole of it selected: a form field is *corrected* as often as it
            // is answered, and losing an address to the first keystroke is the
            // one thing that would make this worse than a pen.
            if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), response.id) {
                let at = egui::text::CCursor::new(entry.text.chars().count());
                state
                    .cursor
                    .set_char_range(Some(egui::text::CCursorRange::one(at)));
                state.store(ui.ctx(), response.id);
            }
        }
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.close_field(false);
            return;
        }
        let landed =
            ui.input(|i| i.key_pressed(egui::Key::Enter) && (!multiline || i.modifiers.command));
        if landed {
            self.close_field(true);
            return;
        }
        if response.lost_focus() {
            response.request_focus();
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// The toast for a followed link names the site and not the path — a long
    /// query string is a notice wider than the window, and a long path is
    /// where a convincing-looking host would be hidden.
    #[test]
    fn a_links_toast_names_the_site() {
        assert_eq!(link_host("https://example.com/docs/a?b=1#c"), "example.com");
        assert_eq!(link_host("http://example.com"), "example.com");
        assert_eq!(link_host("https://example.com:8443/x"), "example.com:8443");
        assert_eq!(
            link_host("mailto:someone@example.com"),
            "someone@example.com"
        );
        // The host is what is shown even when the path is doing its best to
        // look like one.
        assert_eq!(
            link_host("https://evil.example/https://bank.example/login"),
            "evil.example"
        );
    }
}
