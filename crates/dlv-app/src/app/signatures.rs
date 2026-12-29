//! The signature tool: loading the adopted signatures, the pad that draws
//! and adopts a new one, and placing a signature on the page.

use std::time::Instant;

use crate::edit::{annotate, Tool};
use crate::ui;

use super::App;

impl App {
    // ── Signatures (§6 M9) ─────────────────────────────────────────────────

    /// The adopted signatures, read from disk the first time anybody asks.
    pub(super) fn adopted(&mut self) -> &[dlv_doc::Signature] {
        self.signatures
            .get_or_insert_with(dlv_doc::signature::load_all)
    }

    /// `n`, and the signature slot: arm the tool with the signature in hand —
    /// or, with none adopted, ask which signature that would be.
    ///
    /// A tool whose mark has not been chosen yet is not a tool, it is a
    /// question, and the honest thing to do with a question is ask it.
    pub(super) fn arm_signature(&mut self) {
        // Reaching for it is a request to edit, exactly as reaching for any
        // other tool is — and the media question can only be asked once there
        // is a session to ask it of.
        if !self.edit_mode {
            self.toggle_edit();
            if !self.edit_mode {
                return;
            }
        }
        // A document this cannot be used on goes through `set_tool`, which is
        // where the sentence saying why lives. Otherwise `n` on a screenshot
        // would open the signature pad for a tool with nowhere to put its
        // output.
        if !self.edit.as_ref().is_some_and(|s| s.media.has_signature()) {
            self.set_tool(Tool::Signature);
            return;
        }
        if self.adopted().is_empty() {
            self.open_signature_pad();
            return;
        }
        self.set_tool(Tool::Signature);
    }

    /// Forget the adopted signature at `i`: off the list, and its file off the
    /// disk (§6 M9's review pass).
    ///
    /// **Where the selection lands is the whole of the design.** Removing the
    /// one in hand leaves the hand empty, and an empty hand has to be filled
    /// with something honest: the *next* one along, or — if that was the last
    /// signature there was — nothing at all, which is the state `n` and the
    /// toolbar button both answer by asking which signature you mean. The tool
    /// goes back to select in that case, because a signature tool with no
    /// signature is a crosshair that would draw nothing.
    pub(super) fn forget_signature(&mut self, i: usize) {
        let Some(sig) = self.adopted().get(i).cloned() else {
            return;
        };
        // The disk first, then the list — `adopt_signature`'s order, for
        // `adopt_signature`'s reason: the two must not be able to disagree,
        // and the moment to say so is the moment it happened.
        if let Err(e) = dlv_doc::signature::forget(&sig) {
            self.toasts
                .notify(format!("Could not remove the signature: {e}"), true);
            return;
        }
        if let Some(list) = &mut self.signatures {
            if i < list.len() {
                list.remove(i);
            }
        }
        let list = self.adopted().to_vec();
        let empty = list.is_empty();
        if let Some(state) = &mut self.edit {
            // Not `set_signatures`, which lands on the newest: a removal should
            // move the selection as little as it can. The one after the hole,
            // held to the list — and off the end of it, the one before.
            let was = state.signature;
            state.signatures = list;
            state.signature = match was {
                _ if empty => None,
                Some(sel) if sel > i => Some(sel - 1),
                Some(sel) if sel == i => Some(sel.min(state.signatures.len() - 1)),
                other => other.or(Some(state.signatures.len() - 1)),
            };
            if empty && state.tool == Tool::Signature {
                state.tool = Tool::Pan;
            }
        }
        self.toasts.notify(format!("Removed {}", sig.label), false);
    }

    /// Open the modal. It is reachable from the dropdown's last row, from `n`
    /// with nothing adopted, and from the right-click menu.
    pub(super) fn open_signature_pad(&mut self) {
        // A signature is placed on a document, so opening the card is also a
        // request to edit — the same rule reaching for a tool follows.
        if !self.edit_mode {
            self.toggle_edit();
            if !self.edit_mode {
                return;
            }
        }
        if let Some(state) = &mut self.edit {
            state.close_menus();
            annotate::commit_text(state);
            state.close_duration_field(true);
        }
        self.sigpad = Some(ui::signature::Pad::new());
    }

    /// Adopt what is on the card: write it to the data directory, put it at the
    /// end of the list, select it, and arm the tool with it.
    pub(super) fn adopt_signature(&mut self) {
        let Some(pad) = &self.sigpad else { return };
        let sig = match pad.signature() {
            Ok(sig) => sig,
            Err(e) => {
                if let Some(pad) = &mut self.sigpad {
                    pad.error = Some(e);
                }
                return;
            }
        };
        // Written first, then remembered: a signature the app has and the disk
        // does not is one that disappears at the next launch, and saying so at
        // the moment of adoption is the only moment anybody could act on it.
        let mut adopted = sig.clone();
        match dlv_doc::signature::adopt(&sig) {
            Ok(path) => adopted.path = Some(path),
            Err(e) => {
                self.toasts
                    .notify(format!("Could not keep the signature: {e}"), true);
                return;
            }
        }
        let label = adopted.label.clone();
        self.signatures.get_or_insert_with(Vec::new).push(adopted);
        let list = self.adopted().to_vec();
        if let Some(state) = &mut self.edit {
            state.set_signatures(list);
        }
        self.sigpad = None;
        self.set_tool(Tool::Signature);
        self.toasts
            .notify(format!("Adopted {label} — drag on the page to sign"), false);
    }

    /// The pointer, while the card is up. Modal, like Save-as: clicks land on
    /// it and on nothing else.
    pub(super) fn signature_pad_pointer(
        &mut self,
        area: egui::Rect,
        pointer: &crate::edit::Pointer,
    ) -> bool {
        use ui::signature::Target;

        let Some(pos) = pointer.pos else { return true };
        let Some(pad) = &self.sigpad else {
            return false;
        };
        let target = ui::signature::hit(area, pad, pos);
        let covers = ui::signature::covers(area, pad, pos);
        let canvas = ui::signature::layout(area, pad).canvas;

        // A stroke in progress owns the pointer until it is let go, even if it
        // wanders off the canvas — a pen that stops writing at the edge of the
        // paper is a pen that loses the tail of every signature.
        if self.sigpad.as_ref().is_some_and(|p| p.drawing) {
            if let (Some(canvas), Some(pad)) = (canvas, &mut self.sigpad) {
                let at = dlv_doc::edit::Point::new(pos.x - canvas.left(), pos.y - canvas.top());
                pad.draw_to(at);
                if pointer.released || !pointer.down {
                    pad.release();
                }
            }
            self.cursor = Some(egui::CursorIcon::Crosshair);
            return true;
        }

        self.bar_hot = target.map(|t| ui::editbar::Hit::ExportRow(ui::signature::hover_id(t)));
        self.cursor = Some(match target {
            Some(Target::Canvas) => egui::CursorIcon::Crosshair,
            Some(Target::Name) => egui::CursorIcon::Text,
            Some(_) => egui::CursorIcon::PointingHand,
            None => egui::CursorIcon::Default,
        });

        if pointer.pressed {
            match target {
                Some(Target::Canvas) => {
                    if let (Some(canvas), Some(pad)) = (canvas, &mut self.sigpad) {
                        pad.press(dlv_doc::edit::Point::new(
                            pos.x - canvas.left(),
                            pos.y - canvas.top(),
                        ));
                    }
                }
                Some(t) => {
                    self.bar_press = Some((
                        ui::editbar::Hit::ExportRow(ui::signature::hover_id(t)),
                        Instant::now(),
                        false,
                    ));
                }
                // A click outside the card closes it — the same thing clicking
                // off any modal does, and nothing is lost that was not going to
                // be thrown away by Cancel anyway.
                None if !covers => self.sigpad = None,
                None => {}
            }
        }
        if pointer.released {
            if let Some((pressed, _, _)) = self.bar_press.take() {
                let same = target
                    .map(|t| ui::editbar::Hit::ExportRow(ui::signature::hover_id(t)) == pressed);
                if same == Some(true) {
                    match target {
                        Some(Target::Tab(mode)) => {
                            if let Some(pad) = &mut self.sigpad {
                                pad.set_mode(mode);
                            }
                        }
                        Some(Target::Clear) => {
                            if let Some(pad) = &mut self.sigpad {
                                pad.clear();
                            }
                        }
                        Some(Target::Adopt) => self.adopt_signature(),
                        Some(Target::Cancel) | Some(Target::Close) => self.sigpad = None,
                        _ => {}
                    }
                }
            }
        }
        true
    }

    /// The card's own keyboard, while it is up. Three keys and no more: Enter
    /// adopts, Esc closes, and `0` clears the canvas — the same key that
    /// resets every other card in the app, meaning the same thing one level in.
    ///
    /// `←`/`→` walk the tabs, but only on the drawn side: on the typed one the
    /// horizontal arrows belong to the caret, and a tab pair that stole them
    /// would make a name impossible to correct in the middle.
    pub(super) fn route_signature_pad(&mut self, ctx: &egui::Context) {
        use egui::Key;
        use ui::signature::Mode;

        let (enter, esc, reset, left, right) = ctx.input(|i| {
            (
                i.key_pressed(Key::Enter),
                i.key_pressed(Key::Escape),
                i.key_pressed(Key::Num0),
                i.key_pressed(Key::ArrowLeft),
                i.key_pressed(Key::ArrowRight),
            )
        });
        let typing = self.sigpad.as_ref().is_some_and(|p| p.claims_keyboard());
        if esc {
            self.sigpad = None;
            return;
        }
        if enter {
            self.adopt_signature();
            return;
        }
        let Some(pad) = &mut self.sigpad else { return };
        if !typing {
            if reset {
                pad.clear();
            }
            if right {
                pad.set_mode(Mode::Type);
            } else if left {
                pad.set_mode(Mode::Draw);
            }
        }
    }

    /// Draw the card, and put the real text widget into the hole the painter
    /// left for it — the same division of labor the Save-as card uses.
    pub(super) fn draw_signature_pad(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        area: egui::Rect,
    ) {
        let Some(pad) = &mut self.sigpad else { return };
        let layout = ui::signature::draw(painter, area, pad, &self.hovers);
        let Some(field) = layout.name else { return };
        let response = ui.put(
            field.shrink2(egui::vec2(11.0, 0.0)),
            egui::TextEdit::singleline(&mut pad.name)
                .font(egui::FontId::proportional(13.0))
                .vertical_align(egui::Align::Center)
                .margin(egui::Margin::ZERO)
                .frame(egui::Frame::NONE)
                .hint_text("Your name")
                .desired_width(f32::INFINITY),
        );
        if response.changed() {
            pad.error = None;
        }
        // The typed tab has exactly one thing to type into, so the field never
        // gives the focus up while it is showing.
        if !response.has_focus() {
            response.request_focus();
        }
        if pad.field_fresh && response.has_focus() {
            pad.field_fresh = false;
        }
    }
}
