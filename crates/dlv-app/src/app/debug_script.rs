//! The `DLV_DEBUG_CMDS` self-test script: its steps, the script runner that
//! hands them out one interval at a time, and the scripted pointer drag.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::command::Command;

/// The `DLV_DEBUG_CMDS` self-test hook (§8): a comma-separated command script
/// executed one step per interval once the window is on screen, so a milestone
/// can be driven for real without an input-injection stack.
/// One step of the debug script. M1 had only commands; M4 adds a synthetic
/// **pointer drag**, because an arrow, a box and a crop are drags and there is
/// no keyboard spelling of one (§8).
#[derive(Debug, Clone)]
pub(super) enum Step {
    /// A command, plus the text a step may carry (`rename=new.png`,
    /// `text=hello`, `export=avif`) for the commands that open a field.
    Cmd(Command, Option<String>),
    /// `drag=x1,y1,x2,y2` in window points.
    Drag(egui::Pos2, egui::Pos2),
    /// `handdrag=x1:y1:x2:y2` — the same four numbers, delivered as a **real
    /// pointer** (2026-08-08).
    ///
    /// `drag=` is the *edit layer's* pointer: it replaces `crate::edit::Pointer`
    /// inside `edit_pointer` and the view layers under it never see it — which
    /// is exactly right for drawing an arrow, and exactly wrong for asking
    /// *which layer gets this drag*. The orbit camera, the scrubber and the
    /// gesture machine read `gesture::Input`, and nothing in `drag=` reaches it,
    /// so the leak Brian found (a card's slider also orbiting the model behind
    /// it) could not be photographed at all. This one is written into `Input`
    /// itself, so every layer answers it the way it answers a hand.
    HandDrag(egui::Pos2, egui::Pos2),
    /// `dismiss=<points>` — hold the pan-y dismiss at this drop, positive
    /// downwards, so the affordance it draws can be captured. It is the one
    /// gesture with no keyboard spelling *and* no pointer path the edit layer
    /// would accept (a synthetic `drag=` is consumed by edit mode), and its
    /// whole job is a picture, so a script has to be able to hold it still.
    Dismiss(f32),
    /// `swipe=<points>` — hold the pan-x **sibling** handoff at this offset,
    /// positive rightwards (which reveals the file *before* the one on screen).
    ///
    /// The third member of the family, for the same reason as the other two: a
    /// swipe in flight draws the file in hand and the neighbor a viewport away
    /// as one strip, a synthetic press walks through that in four frames, and
    /// what the neighbor slot puts there — a real texture, a stand-in, a ghost
    /// slab — is a thing only a held gesture can be photographed showing.
    Swipe(f32),
    /// `pagedrag=<points>` — hold the pan-y **page** handoff at this offset,
    /// positive downwards (which reveals the page *before* the one on screen).
    /// The dismiss's own reason, for the dismiss's sibling: a page turn in
    /// flight shows two pages moving as one strip, and that is a picture no
    /// keyboard spelling and no synthetic press can produce.
    PageDrag(f32),
    /// `pagedrop=<points>` — the same hold, **let go** in the same step: what
    /// the finger does at the end of a swipe, which decides between turning the
    /// page and springing back. `pagedrag=` can hold a gesture still but never
    /// end one, and how a release *continues* — from the drop, or from the far
    /// edge all over again — is a thing only a release can show.
    PageDrop(f32),
    /// `tap` — a click on the picture, which on a clip is play/pause *and*
    /// the flash that confirms it. `play-pause` is the keystroke and does not
    /// flash, on purpose, so there is no command spelling of this either.
    Tap,
    /// `type=some words` — put text in the open annotation field and **leave
    /// it open**, which `confirm=` cannot do because confirming is its whole
    /// job. The field while it is being typed into is a thing with a look of
    /// its own, and a script has to be able to photograph it.
    Type(String),
    /// `section=<0..1>` — put the section plane (§6 M14) at this fraction of
    /// the part, the dismiss's reason again: the plane is slid with `Ctrl` and
    /// the pointer, a synthetic `drag=` carries no modifier, and where the cut
    /// *is* is the whole of what a shot of it shows.
    Section(f32),
    /// `cutdrag=<dx>:<dy>` — the plane **dragged**, in window points, `dy`
    /// positive downwards (the review's first item).
    ///
    /// `section=` above names where the plane ends up and skips the gesture;
    /// this is the gesture, which is the half that was wrong. It runs
    /// `ModelView::drag_section` with exactly the deltas a hand's `Ctrl`-drag
    /// produces, so what it exercises is the arithmetic that decides *which
    /// way* — the direction of the drag against the plane's normal projected
    /// into the window. What it does not exercise is the one line in
    /// `model_pointer` that reads `input.ctrl`, which no synthetic pointer
    /// carries and which M14 already shipped unchanged.
    CutDrag(f32, f32),
    /// `menu=x:y` — open the right-click menu at a point, in window points.
    /// The second button has no keyboard spelling and `drag=` is the *primary*
    /// one, so this is the only way a script can reach the one overlay whose
    /// entire content is decided by what else is on screen.
    Menu(egui::Pos2),
    /// `chord` — arm the `s` prefix with its delay already served, so the
    /// which-key card is up for the shot. The commands the card teaches all
    /// have `Cmd` spellings; the *card* is reached only by a real half-pressed
    /// key, which a script does not have.
    Chord,
}

impl Step {
    fn label(&self) -> &'static str {
        match self {
            Step::Cmd(cmd, _) => cmd.name(),
            Step::Drag(..) => "drag",
            Step::HandDrag(..) => "handdrag",
            Step::Dismiss(..) => "dismiss",
            Step::Swipe(..) => "swipe",
            Step::PageDrag(..) => "pagedrag",
            Step::PageDrop(..) => "pagedrop",
            Step::Tap => "tap",
            Step::Type(..) => "type",
            Step::Section(..) => "section",
            Step::CutDrag(..) => "cutdrag",
            Step::Menu(..) => "menu",
            Step::Chord => "chord",
        }
    }
}

pub(super) struct DebugScript {
    pub(super) steps: Vec<Step>,
    pub(super) next: usize,
    /// Set on the first present; the script starts from there, not from
    /// process start, so it never races the window.
    pub(super) started: Option<Instant>,
    pub(super) interval: Duration,
    /// `DLV_DEBUG_SHOT` prefix: one PNG of the real framebuffer per step.
    pub(super) shot_prefix: Option<PathBuf>,
    /// How many shots have been written, for the file-name counter.
    pub(super) shots: usize,
    /// A capture waiting for its animation to settle: when, and what to call it.
    pub(super) shot_at: Option<(Instant, &'static str)>,
}

impl DebugScript {
    pub(super) fn from_env() -> Option<DebugScript> {
        let raw = std::env::var("DLV_DEBUG_CMDS").ok()?;
        let shot_prefix = std::env::var_os("DLV_DEBUG_SHOT").map(PathBuf::from);
        let interval = std::env::var("DLV_DEBUG_INTERVAL_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(200);
        let mut steps = Vec::new();
        for step in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let (name, arg) = match step.split_once('=') {
                Some((n, a)) => (n.trim(), Some(a.trim().to_string())),
                None => (step, None),
            };
            // Both spellings work: the shell-friendly `zoom_in` and the
            // canonical `zoom-in` that `keymap.toml` uses.
            let canonical = name.replace('_', "-");
            if canonical == "pagedrag" {
                match arg.as_deref().and_then(|a| a.trim().parse::<f32>().ok()) {
                    Some(offset) => steps.push(Step::PageDrag(offset)),
                    None => log::warn!("DLV_DEBUG_CMDS: pagedrag wants a number of points"),
                }
                continue;
            }
            if canonical == "pagedrop" {
                match arg.as_deref().and_then(|a| a.trim().parse::<f32>().ok()) {
                    Some(offset) => steps.push(Step::PageDrop(offset)),
                    None => log::warn!("DLV_DEBUG_CMDS: pagedrop wants a number of points"),
                }
                continue;
            }
            if canonical == "swipe" {
                match arg.as_deref().and_then(|a| a.trim().parse::<f32>().ok()) {
                    Some(offset) => steps.push(Step::Swipe(offset)),
                    None => log::warn!("DLV_DEBUG_CMDS: swipe wants an offset in points"),
                }
                continue;
            }
            if canonical == "dismiss" {
                match arg.as_deref().and_then(|a| a.trim().parse::<f32>().ok()) {
                    Some(drop) => steps.push(Step::Dismiss(drop)),
                    None => log::warn!("DLV_DEBUG_CMDS: dismiss wants a drop in points"),
                }
                continue;
            }
            // `cutdrag=dx:dy` — the review's first item. `section=` names where
            // the plane ends up; this is the *gesture*, which is the half that
            // was wrong: a drag of `dx`/`dy` window points with `Ctrl` held,
            // run through `ModelView::drag_section` exactly as a hand's is.
            if canonical == "cutdrag" {
                match arg
                    .as_deref()
                    .and_then(|a| a.split_once(':'))
                    .and_then(|(x, y)| Some((x.trim().parse().ok()?, y.trim().parse().ok()?)))
                {
                    Some((dx, dy)) => steps.push(Step::CutDrag(dx, dy)),
                    None => log::warn!("DLV_DEBUG_CMDS: cutdrag wants dx:dy in window points"),
                }
                continue;
            }
            if canonical == "section" {
                match arg.as_deref().and_then(|a| a.trim().parse::<f32>().ok()) {
                    Some(t) => steps.push(Step::Section(t)),
                    None => log::warn!("DLV_DEBUG_CMDS: section wants a fraction, 0 to 1"),
                }
                continue;
            }
            if canonical == "menu" {
                match arg
                    .as_deref()
                    .and_then(|a| a.split_once(':'))
                    .and_then(|(x, y)| Some((x.trim().parse().ok()?, y.trim().parse().ok()?)))
                {
                    Some((x, y)) => steps.push(Step::Menu(egui::pos2(x, y))),
                    None => log::warn!("DLV_DEBUG_CMDS: menu wants x:y in window points"),
                }
                continue;
            }
            if canonical == "tap" {
                steps.push(Step::Tap);
                continue;
            }
            if canonical == "chord" {
                steps.push(Step::Chord);
                continue;
            }
            if canonical == "type" {
                steps.push(Step::Type(arg.clone().unwrap_or_default()));
                continue;
            }
            if canonical == "drag" || canonical == "handdrag" {
                let hand = canonical == "handdrag";
                match parse_drag(arg.as_deref(), hand) {
                    Some(step) => steps.push(step),
                    None => log::warn!("DLV_DEBUG_CMDS: {canonical} wants x1,y1,x2,y2"),
                }
                continue;
            }
            match Command::from_name(&canonical) {
                Some(c) => steps.push(Step::Cmd(c, arg)),
                None => log::warn!("DLV_DEBUG_CMDS: unknown command '{name}'"),
            }
        }
        if steps.is_empty() {
            return None;
        }
        log::info!("DLV_DEBUG_CMDS: {} step(s) every {interval}ms", steps.len());
        Some(DebugScript {
            steps,
            next: 0,
            started: None,
            interval: Duration::from_millis(interval),
            shot_prefix,
            shots: 0,
            shot_at: None,
        })
    }

    /// The step due now, if any.
    pub(super) fn due(&mut self, now: Instant) -> Option<Step> {
        let started = self.started?;
        if self.next >= self.steps.len() {
            return None;
        }
        let due_at = started + self.interval * (self.next as u32 + 1);
        if now < due_at {
            return None;
        }
        let step = self.steps[self.next].clone();
        self.next += 1;
        log::info!(
            "t+{:>6.1}ms  debug-cmd  {}",
            crate::since_start_ms(),
            step.label()
        );
        // Capture near the end of this step's slot, so the 200–300 ms zoom and
        // slide animations the command started have settled by then.
        if self.shot_prefix.is_some() {
            self.shot_at = Some((now + self.interval.mul_f32(0.85), step.label()));
        }
        Some(step)
    }

    /// The next moment the app has to be awake for: a command, or a capture.
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        let started = self.started?;
        let cmd = (self.next < self.steps.len())
            .then(|| started + self.interval * (self.next as u32 + 1));
        let shot = self.shot_at.map(|(at, _)| at);
        match (cmd, shot) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// The file this frame should be captured to, if any. Consumed.
    pub(super) fn take_shot_path(&mut self, now: Instant) -> Option<PathBuf> {
        let prefix = self.shot_prefix.clone()?;
        // The very first frame is captured unprompted, so a script always has
        // a "before" to compare against.
        let label = match self.shot_at {
            Some((at, name)) if now >= at => {
                self.shot_at = None;
                name.to_string()
            }
            _ if self.shots == 0 && self.started.is_some() => "start".to_string(),
            _ => return None,
        };
        self.shots += 1;
        Some(PathBuf::from(format!(
            "{}-{:02}-{label}.png",
            prefix.display(),
            self.shots
        )))
    }
}

fn parse_drag(arg: Option<&str>, hand: bool) -> Option<Step> {
    let parts: Vec<f32> = arg?
        .split(&[',', ':'][..])
        .filter_map(|s| s.trim().parse::<f32>().ok())
        .collect();
    match parts[..] {
        [x1, y1, x2, y2] if hand => Some(Step::HandDrag(egui::pos2(x1, y1), egui::pos2(x2, y2))),
        [x1, y1, x2, y2] => Some(Step::Drag(egui::pos2(x1, y1), egui::pos2(x2, y2))),
        _ => None,
    }
}

/// A scripted pointer drag, played out one phase per frame so the app sees the
/// same press / move / release sequence a hand would produce (§8).
pub(super) struct SynthDrag {
    pub(super) from: egui::Pos2,
    pub(super) to: egui::Pos2,
    pub(super) phase: usize,
}

impl SynthDrag {
    /// The pointer state for this frame, and whether there are more frames.
    pub(super) fn step(&mut self) -> (crate::edit::Pointer, bool) {
        let mid = egui::pos2(
            (self.from.x + self.to.x) / 2.0,
            (self.from.y + self.to.y) / 2.0,
        );
        let pointer = match self.phase {
            0 => crate::edit::Pointer {
                pos: Some(self.from),
                down: true,
                pressed: true,
                released: false,
                double: false,
                shift: false,
            },
            1 => crate::edit::Pointer {
                pos: Some(mid),
                down: true,
                pressed: false,
                released: false,
                double: false,
                shift: false,
            },
            2 => crate::edit::Pointer {
                pos: Some(self.to),
                down: true,
                pressed: false,
                released: false,
                double: false,
                shift: false,
            },
            _ => crate::edit::Pointer {
                pos: Some(self.to),
                down: false,
                pressed: false,
                released: true,
                shift: false,
                double: false,
            },
        };
        self.phase += 1;
        (pointer, self.phase <= 3)
    }
}
