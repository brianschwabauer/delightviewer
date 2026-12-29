//! Keymap engine (§3, §5): one table of `(context, chord-sequence) → Command`,
//! most-specific-context-wins, chord prefixes (`s s`), transport keys
//! `j k l [ ]` hard-reserved, and user overrides from
//! `~/.config/delightviewer/keymap.toml`.
//!
//! **Copied**, not shared, from `delightvideo/crates/dv-app/src/keymap.rs`
//! (§3 says so explicitly): the engine is a couple of hundred lines and the
//! two tables have nothing in common, so a shared crate would only couple two
//! apps' key policy together for no benefit.

use egui::Key;

use crate::command::Command;

/// Binding contexts, most-specific-wins at lookup time (§5).
///
/// `Edit` and `Pdf` exist now although only `Global` and `View` bindings are
/// live in M1 — the enum is what the router's context stack is written
/// against, and adding a variant later would mean revisiting every `match`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Context {
    Global,
    View,
    /// M4: the `Tab`-toggled markup/crop/grade mode.
    Edit,
    /// M3: stacked on top of View while a PDF is open.
    Pdf,
    /// Stacked on top of Edit while the grade panel is open: the panel's
    /// own keys, which shadow the folder's and the toolbar's for exactly as
    /// long as it is up.
    Grade,
}

impl Context {
    pub fn from_name(s: &str) -> Option<Context> {
        Some(match s {
            "global" => Context::Global,
            "view" => Context::View,
            "edit" => Context::Edit,
            "pdf" => Context::Pdf,
            "grade" => Context::Grade,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Mods {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

impl Mods {
    pub const NONE: Mods = Mods {
        ctrl: false,
        shift: false,
        alt: false,
    };
    pub const SHIFT: Mods = Mods {
        ctrl: false,
        shift: true,
        alt: false,
    };
    pub fn from_egui(m: egui::Modifiers) -> Mods {
        Mods {
            ctrl: m.command,
            shift: m.shift,
            alt: m.alt,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Chord {
    pub mods: Mods,
    pub key: Key,
}

impl Chord {
    pub const fn plain(key: Key) -> Chord {
        Chord {
            mods: Mods::NONE,
            key,
        }
    }
    pub const fn shift(key: Key) -> Chord {
        Chord {
            mods: Mods::SHIFT,
            key,
        }
    }
    /// Human-readable label for the help overlay ("Ctrl+s", "g g", "?").
    ///
    /// **The case is the key you press.** egui names every letter key with a
    /// capital, so the help sheet used to teach `A`, `D`, `S` for keys that are
    /// pressed unshifted — thirty rows telling you to hold Shift for things
    /// that do not want it. A letter is printed lowercase unless the binding
    /// really carries Shift, in which case the capital *is* the "Shift+" and
    /// the prefix comes off: `S` is what the hand does, and `Shift+S` is the
    /// same instruction written twice.
    pub fn label(&self) -> String {
        let mut s = String::new();
        if self.mods.ctrl {
            s.push_str("Ctrl+");
        }
        if self.mods.alt {
            s.push_str("Alt+");
        }
        // Shifted punctuation gets its shifted symbol instead of "Shift+".
        if self.mods.shift {
            if let Some(sym) = shifted_symbol(self.key) {
                if !self.mods.ctrl && !self.mods.alt {
                    return sym.to_string();
                }
                s.push_str(sym);
                return s;
            }
            match letter(self.key) {
                Some(c) => {
                    s.push(c);
                    return s;
                }
                None => s.push_str("Shift+"),
            }
        } else if let Some(c) = letter(self.key) {
            s.push(c.to_ascii_lowercase());
            return s;
        }
        s.push_str(key_label(self.key));
        s
    }
}

/// The single ASCII letter a key is, if it is one. Not `key_label`'s job: that
/// answers "what is this key called", and `A` is the name of a key whose
/// unshifted label is `a`.
fn letter(key: Key) -> Option<char> {
    let name = key.name();
    let mut chars = name.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphabetic() => Some(c),
        _ => None,
    }
}

fn shifted_symbol(key: Key) -> Option<&'static str> {
    Some(match key {
        Key::OpenBracket => "{",
        Key::CloseBracket => "}",
        Key::Comma => "<",
        Key::Period => ">",
        Key::Semicolon => ":",
        Key::Slash => "?",
        Key::Num9 => "(",
        Key::Num0 => ")",
        _ => return None,
    })
}

fn key_label(key: Key) -> &'static str {
    match key {
        Key::Space => "Space",
        Key::Tab => "Tab",
        Key::Enter => "Enter",
        Key::Escape => "Esc",
        Key::ArrowUp => "⏶",
        Key::ArrowDown => "⏷",
        Key::ArrowLeft => "⏴",
        Key::ArrowRight => "⏵",
        Key::Home => "Home",
        Key::End => "End",
        Key::PageUp => "PgUp",
        Key::PageDown => "PgDn",
        Key::OpenBracket => "[",
        Key::CloseBracket => "]",
        Key::Semicolon => ";",
        Key::Quote => "'",
        Key::Comma => ",",
        Key::Period => ".",
        Key::Slash => "/",
        Key::Backslash => "\\",
        Key::Backtick => "`",
        Key::Minus => "-",
        Key::Equals => "=",
        // egui's own name for this one is "Questionmark", which is what the
        // help sheet and the context menu were printing beside `Keymap help` —
        // a key nobody has, spelled out, where the glyph on the key goes.
        Key::Questionmark => "?",
        other => other.name(),
    }
}

/// The keys hard-reserved for transport in every context (§5): `j k l [ ]`.
/// Their shifted forms go with them — `L` is the loop and `{`/`}` would be the
/// same mistake as `[`/`]`.
/// Non-`Global` bindings of these are rejected at registration, and so are
/// user overrides that try it.
pub const RESERVED_TRANSPORT_KEYS: &[Key] =
    &[Key::J, Key::K, Key::L, Key::OpenBracket, Key::CloseBracket];

fn is_reserved(key: Key) -> bool {
    RESERVED_TRANSPORT_KEYS.contains(&key)
}

/// The tool keys (§5), bound in **both** View and Edit: pressing one from view
/// mode enters edit mode with that tool in hand, and pressing it in edit mode
/// just switches tools. Registering the same command twice is what keeps those
/// two readings a single table entry rather than two that can drift.
const TOOL_KEYS: &[(Key, Command)] = &[
    (Key::V, Command::ToolPan),
    (Key::A, Command::ToolArrow),
    (Key::B, Command::ToolBox),
    (Key::E, Command::ToolEllipse),
    (Key::H, Command::ToolHighlight),
    (Key::P, Command::ToolPen),
    (Key::T, Command::ToolText),
    (Key::N, Command::ToolSignature),
    (Key::X, Command::ToolPixelate),
    (Key::C, Command::ToolCrop),
];

/// **The `s` chords** (§5), in the order the helper modal lists them.
///
/// `s` on its own is a prefix now rather than a save: the second letter says
/// *what comes out*, and `s s` is the one that was always there. Everything in
/// this list is a save of the file on screen — which is why the whole family
/// hangs off the save key rather than off a menu — and a format the document
/// cannot produce is simply not offered (`App::save_chords`).
pub const SAVE_CHORDS: &[(Key, Command)] = &[
    (Key::S, Command::Save),
    (Key::P, Command::ExportPng),
    (Key::J, Command::ExportJpeg),
    (Key::A, Command::ExportAvif),
    (Key::W, Command::ExportWeb),
    (Key::G, Command::ExportGif),
    (Key::M, Command::ExportMp4),
    (Key::D, Command::ExportPdf),
    (Key::V, Command::ExportSvg),
    (Key::F, Command::SaveFrame),
    (Key::Y, Command::ExportClipboard),
    (Key::Period, Command::ExportRepeat),
    (Key::O, Command::ExportReveal),
];

/// The shifted second letters: **the same save with its settings showing.**
///
/// The two saves that have a card of their own get the command that opens it;
/// the eight formats keep their own command and the router reads the Shift, so
/// `s J` is `s j` with the card open rather than a thirteenth thing to
/// remember. The chords with no entry here — the clipboard, the repeat, the
/// reveal — have no settings to show.
const SAVE_CHORDS_SHIFTED: &[(Key, Command)] = &[
    (Key::S, Command::SaveAs),
    (Key::F, Command::SaveFrameAs),
    (Key::P, Command::ExportPng),
    (Key::J, Command::ExportJpeg),
    (Key::A, Command::ExportAvif),
    (Key::W, Command::ExportWeb),
    (Key::G, Command::ExportGif),
    (Key::M, Command::ExportMp4),
    (Key::D, Command::ExportPdf),
    (Key::V, Command::ExportSvg),
];

#[derive(Debug, Clone, thiserror::Error, PartialEq)]
pub enum KeymapError {
    #[error("key '{0}' is hard-reserved for transport and can only be bound globally")]
    ReservedKey(String),
    #[error("binding for {0:?} conflicts with an existing binding in the same context")]
    Conflict(String),
    #[error("cannot parse key chord '{0}'")]
    BadChord(String),
}

#[derive(Debug, Clone)]
struct Entry {
    context: Context,
    seq: Vec<Chord>,
    cmd: Command,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Lookup {
    /// A full sequence matched.
    Match(Command),
    /// The chords so far are a strict prefix of at least one binding.
    Prefix,
    /// Nothing matches.
    None,
}

#[derive(Default)]
pub struct Keymap {
    entries: Vec<Entry>,
}

impl Keymap {
    pub fn register(
        &mut self,
        context: Context,
        seq: Vec<Chord>,
        cmd: Command,
    ) -> Result<(), KeymapError> {
        assert!(!seq.is_empty());
        // **The reservation is on the key you press**, which is the first
        // chord of a sequence and only that one. A continuation is not a
        // keystroke the transport can ever see: with `s` pending, `j` is
        // looked up as `s j` and the Global `j` is never consulted — so
        // refusing `s j` would protect the shuttle from a press that cannot
        // reach it, at the cost of the one obvious letter for JPEG.
        if context != Context::Global && seq.first().is_some_and(|c| is_reserved(c.key)) {
            return Err(KeymapError::ReservedKey(
                seq.iter().map(|c| c.label()).collect::<Vec<_>>().join(" "),
            ));
        }
        if self
            .entries
            .iter()
            .any(|e| e.context == context && e.seq == seq)
        {
            return Err(KeymapError::Conflict(
                seq.iter().map(|c| c.label()).collect::<Vec<_>>().join(" "),
            ));
        }
        self.entries.push(Entry { context, seq, cmd });
        Ok(())
    }

    /// Remove any binding of `seq` in `context` (used by user overrides so a
    /// rebind replaces the default rather than conflicting with it).
    fn unregister(&mut self, context: Context, seq: &[Chord]) {
        self.entries
            .retain(|e| !(e.context == context && e.seq == seq));
    }

    /// Look up `pending + [chord]` against the active context stack, most
    /// specific context first (`contexts` must be ordered specific → general).
    pub fn lookup(&self, contexts: &[Context], pending: &[Chord], chord: Chord) -> Lookup {
        let mut seq: Vec<Chord> = pending.to_vec();
        seq.push(chord);
        let mut saw_prefix = false;
        for &ctx in contexts {
            for e in self.entries.iter().filter(|e| e.context == ctx) {
                if e.seq == seq {
                    return Lookup::Match(e.cmd);
                }
                if e.seq.len() > seq.len() && e.seq.starts_with(&seq) {
                    saw_prefix = true;
                }
            }
        }
        if saw_prefix {
            Lookup::Prefix
        } else {
            Lookup::None
        }
    }

    /// The binding to *advertise* for a command, in the help overlay.
    ///
    /// The easiest one to press wins: fewest chords, then the cheapest
    /// modifiers, and only then the Global one. A command bound both to `↑` in
    /// view mode and to `Shift`+`↑` everywhere should be taught as `↑` — the
    /// shifted form exists for the contexts where the plain key is spoken for,
    /// which is not something a help sheet needs to explain.
    ///
    /// **Not all modifiers cost the same**, which is why the second key is a
    /// weight and not a count. `Shift` on a letter is not a chord anybody
    /// thinks of as one — it is a capital, one hand, the thing you do to type
    /// your own name — while `Ctrl` and `Alt` are a reach and a claw. Counting
    /// them alike taught `Ctrl`+`r` for the redo when `U` was sitting right
    /// there next to the undo. So shift is 1 and the real modifiers are 2, and
    /// a shifted letter now beats a control key at the same chord count.
    pub fn binding_label(&self, cmd: Command) -> Option<String> {
        let fmt = |e: &Entry| {
            e.seq
                .iter()
                .map(|c| c.label())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let mods = |e: &Entry| {
            e.seq
                .iter()
                .map(|c| c.mods.shift as u32 + 2 * c.mods.ctrl as u32 + 2 * c.mods.alt as u32)
                .sum::<u32>()
        };
        self.entries
            .iter()
            .filter(|e| e.cmd == cmd)
            .min_by_key(|e| {
                (
                    e.seq.len(),
                    // A grade-panel key is only a key while the panel is up,
                    // so the help teaches one that works everywhere first.
                    e.context == Context::Grade,
                    mods(e),
                    if e.context == Context::Global { 0 } else { 1 },
                )
            })
            .map(fmt)
    }

    /// The default keymap (§5). Panics on registration error — a bad default
    /// table is a programming bug, caught by the constructor unit test.
    pub fn default_bindings() -> Keymap {
        let mut km = Keymap::default();
        let mut reg = |context: Context, seq: Vec<Chord>, cmd: Command| {
            #[allow(clippy::unwrap_used)] // the constructor test verifies this table
            km.register(context, seq, cmd).unwrap();
        };
        use Context::{Edit, Global, Grade, Pdf, View};

        // ── Global (§5) ─────────────────────────────────────────────────────
        reg(Global, vec![Chord::plain(Key::Q)], Command::Quit);
        // Esc is layered by the router, not by the keymap: one command, whose
        // meaning depends on what is on screen (text entry → edit → zoom → quit).
        reg(Global, vec![Chord::plain(Key::Escape)], Command::Escape);
        reg(Global, vec![Chord::plain(Key::Tab)], Command::ToggleEdit);
        reg(Global, vec![Chord::plain(Key::F)], Command::Fullscreen);
        // `?` arrives as one of two things depending on how the compositor
        // reports the logical key: `Shift`+`/`, or the character key egui calls
        // `Questionmark` (with or without the shift flag still attached). All
        // three are the same keystroke to the hand, so all three are bound —
        // binding only the first is why `?` did nothing on Wayland.
        reg(Global, vec![Chord::shift(Key::Slash)], Command::Help);
        reg(Global, vec![Chord::plain(Key::Questionmark)], Command::Help);
        reg(Global, vec![Chord::shift(Key::Questionmark)], Command::Help);

        // Transport — reserved keys, so they can only live here (§5).
        reg(Global, vec![Chord::plain(Key::K)], Command::PlayPause);
        reg(Global, vec![Chord::plain(Key::J)], Command::ShuttleReverse);
        reg(Global, vec![Chord::plain(Key::L)], Command::ShuttleForward);
        // **`L` is the loop**, which is the one thing the ladder keys were
        // missing and the only transport state with nowhere else to live: `m`
        // is the mute, and this is the mute's twin — a switch that belongs to
        // the sitting rather than to the file.
        reg(Global, vec![Chord::shift(Key::L)], Command::ToggleLoop);
        reg(
            Global,
            vec![Chord::plain(Key::OpenBracket)],
            Command::PrevEdge,
        );
        reg(
            Global,
            vec![Chord::plain(Key::CloseBracket)],
            Command::NextEdge,
        );
        // **Space plays what plays and changes how everything else is shown**
        // — one key whose meaning the router decides, the way `Esc` is layered
        // (`App::execute`). `k` stays the play key that is only ever the play
        // key, which is what makes the two readings safe to give one bar.
        reg(
            Global,
            vec![Chord::plain(Key::Space)],
            Command::CycleDisplay,
        );
        reg(Global, vec![Chord::plain(Key::Comma)], Command::StepBack);
        reg(
            Global,
            vec![Chord::plain(Key::Period)],
            Command::StepForward,
        );
        // **The skip is the step's bigger sibling**, and it says so by being
        // the same key with Shift on it — the `d`/`D`, `r`/`R`, `w`/`W`
        // grammar the rest of this table follows. It cost `J`/`L`, which were
        // delightvideo's (§7.3 there) and were only ever "the shifted shuttle
        // keys": a skip is not a rung of that ladder and never behaved like
        // one. `,`/`.` are not reserved, so these are ordinary Global rows.
        reg(Global, vec![Chord::shift(Key::Comma)], Command::SkipBack);
        reg(
            Global,
            vec![Chord::shift(Key::Period)],
            Command::SkipForward,
        );
        reg(Global, vec![Chord::plain(Key::M)], Command::Mute);
        reg(Global, vec![Chord::shift(Key::ArrowUp)], Command::VolumeUp);
        reg(
            Global,
            vec![Chord::shift(Key::ArrowDown)],
            Command::VolumeDown,
        );

        // ── View (§5) ───────────────────────────────────────────────────────
        reg(
            View,
            vec![Chord::plain(Key::ArrowLeft)],
            Command::PrevSibling,
        );
        reg(
            View,
            vec![Chord::plain(Key::ArrowRight)],
            Command::NextSibling,
        );
        // Left/right walks the folder, so up/down is the volume — the pairing
        // every media player on the machine already has, and the axis was
        // unbound. `Shift`+ the same arrows stays bound globally, for the
        // contexts (a PDF's pages) where the plain ones are spoken for.
        reg(View, vec![Chord::plain(Key::ArrowUp)], Command::VolumeUp);
        reg(
            View,
            vec![Chord::plain(Key::ArrowDown)],
            Command::VolumeDown,
        );
        // `g` opens the grade panel from view mode, the same way `c` opens the
        // crop from view mode — reaching for a control *is* the request to
        // edit, and having to press Tab first is a step that carries no
        // information. That costs the `gg` chord, since a bound `g` can never
        // be a prefix of one: first/last in the folder live on Home/End, which
        // is where a reader would look for them anyway. `G` went with `gg` —
        // a lone survivor of a vim pair whose other half is gone is not a
        // convention any more, it is trivia.
        reg(View, vec![Chord::plain(Key::G)], Command::GradePanel);
        reg(View, vec![Chord::plain(Key::Home)], Command::FirstSibling);
        reg(View, vec![Chord::plain(Key::End)], Command::LastSibling);
        // PgUp/PgDn are a *page* of the folder — ten files, the step every list
        // on the machine takes for those keys. A PDF steals them back for its
        // own pages, which is the same trade Home/End already make.
        reg(View, vec![Chord::plain(Key::PageUp)], Command::JumpBack);
        reg(
            View,
            vec![Chord::plain(Key::PageDown)],
            Command::JumpForward,
        );
        reg(View, vec![Chord::plain(Key::Equals)], Command::ZoomIn);
        // `+` is Shift+= on every layout this runs on, and pressing Shift to
        // reach it must not be a different command.
        reg(View, vec![Chord::shift(Key::Equals)], Command::ZoomIn);
        reg(View, vec![Chord::plain(Key::Minus)], Command::ZoomOut);
        // `0` is "put it back the way it was" for whatever is on screen — the
        // *edits* once there are any, and the *view* when there are not. One
        // key, one meaning, whichever of the two you are looking at, and the
        // same key the Edit context binds to the same command.
        //
        // It does cost the zoom reset exactly when a picture is most likely to
        // be both edited and zoomed in, which is why `z` exists: unbound,
        // under the hand, and *only* ever the zoom. `0` is the one you reach
        // for by habit; `z` is the one that cannot surprise you.
        reg(View, vec![Chord::plain(Key::Num0)], Command::ResetEdits);
        reg(View, vec![Chord::plain(Key::Z)], Command::ZoomFit);
        reg(View, vec![Chord::plain(Key::Num1)], Command::ZoomActual);
        reg(View, vec![Chord::plain(Key::Num2)], Command::ZoomDouble);
        // The number row reads as a scale in view mode, so it goes as far as
        // the row's meaning holds: `3` and `4` are the same fact as `1` and
        // `2`. (`5` upward is not — MAX_SCALE is nowhere near 500% of source on
        // anything but a thumbnail, and a key that usually clamps to the same
        // place as the key beside it is a key that teaches nothing.)
        reg(View, vec![Chord::plain(Key::Num3)], Command::ZoomTriple);
        reg(View, vec![Chord::plain(Key::Num4)], Command::ZoomQuadruple);
        reg(View, vec![Chord::plain(Key::I)], Command::ToggleInfo);
        // **`I` is `i` with the other hand's finger on Shift** — this keymap's
        // own grammar for the shift of a key doing the same thing to the same
        // object (`w`/`W` the cut, `y`/`Y` the picture and its path), and the
        // long form of a file's facts is the same object as the short one.
        reg(View, vec![Chord::shift(Key::I)], Command::ToggleDetails);
        // **`w` is what was left, and it is where the left hand already is**
        // (§6 M14). Every other plain letter in View is spoken for — the seven
        // tools, the transport, the file operations, the saves — and the
        // section plane is the one control you reach for *while orbiting*, with
        // the right hand on the mouse and the left on the keys. `w` is under
        // that hand, and the plane slides with `Ctrl` and the same drag, so the
        // gesture never has to change hands.
        reg(View, vec![Chord::plain(Key::W)], Command::SectionPlane);
        // **`W` is the same key with the other hand's finger on Shift** — the
        // shift of a key doing the same thing to the same object is this
        // keymap's own grammar (`y`/`Y` the picture and its path, `d`/`D` the
        // trash and the deletion, `,`/`<` the step and the skip), and which
        // half of the cut you are looking at is the same object as the cut.
        reg(View, vec![Chord::shift(Key::W)], Command::FlipSection);
        reg(View, vec![Chord::plain(Key::Y)], Command::CopyImage);
        reg(View, vec![Chord::shift(Key::Y)], Command::CopyPath);
        reg(View, vec![Chord::plain(Key::Enter)], Command::CopyQuit);
        // `o` opens **another file** — the desktop's own chooser, so a viewer
        // that was launched on one picture is not stuck with the folder it
        // arrived in. It is bound in View only: `o` in edit mode is the out
        // point of a trim, and a key that changes the file out from under a
        // half-marked clip is not a key anyone wants under their hand there.
        reg(View, vec![Chord::plain(Key::O)], Command::OpenFile);
        reg(View, vec![Chord::plain(Key::D)], Command::Trash);
        // The Delete key means what it means everywhere else on the machine,
        // alongside `d`/`D`: gone-but-recoverable, and `Ctrl` for gone. Bound
        // in View, so edit mode's Delete (the selected annotation) still
        // shadows it — deleting a *file* while marking one up is never what
        // the key in your hand was for.
        reg(View, vec![Chord::plain(Key::Delete)], Command::Trash);
        reg(
            View,
            vec![Chord {
                mods: Mods {
                    ctrl: true,
                    shift: false,
                    alt: false,
                },
                key: Key::Delete,
            }],
            Command::Delete,
        );
        // The shifted twin of the shifted-is-more-of-the-same pattern the rest
        // of this table follows: `d` is reversible, `D` is not — which is why
        // the router makes `D` ask before it acts (`ask_delete`): the two are
        // one Shift apart on the most habitual destructive key in the app.
        reg(View, vec![Chord::shift(Key::D)], Command::Delete);
        reg(View, vec![Chord::plain(Key::R)], Command::Rename);
        reg(View, vec![Chord::shift(Key::R)], Command::RenameFresh);
        reg(View, vec![Chord::plain(Key::U)], Command::Undo);
        // `U` is the shifted-is-more-of-the-same pattern applied to the pair
        // that had no unmodified half: every redo was a `Ctrl` chord, so the
        // one command you reach for *immediately after* an unmodified `u`
        // needed the other hand. Now it is the same key with a finger on Shift,
        // in both contexts `u` is bound in.
        reg(View, vec![Chord::shift(Key::U)], Command::Redo);
        // The undo everyone's hands already know, alongside `u`: `Ctrl+z` in,
        // and *both* common redos back out — `Ctrl+Shift+z` and `Ctrl+y` are
        // rival conventions, and honoring only one means being wrong for half
        // of everybody. Global, so they work identically in every context;
        // `Ctrl+r` is registered first so the help sheet teaches it.
        reg(
            Global,
            vec![Chord {
                mods: Mods {
                    ctrl: true,
                    shift: false,
                    alt: false,
                },
                key: Key::R,
            }],
            Command::Redo,
        );
        reg(
            Global,
            vec![Chord {
                mods: Mods {
                    ctrl: true,
                    shift: false,
                    alt: false,
                },
                key: Key::Z,
            }],
            Command::Undo,
        );
        // Global rather than View so it also fires from edit mode mid-
        // annotation — the satty `Ctrl`+`c`: copy the result, close, paste.
        // Inert outside a stdin screenshot session, like Enter.
        reg(
            Global,
            vec![Chord {
                mods: Mods {
                    ctrl: true,
                    shift: false,
                    alt: false,
                },
                key: Key::C,
            }],
            Command::CopyQuit,
        );
        // `Ctrl`+`p` is what every application on the machine means by
        // "print", so it is the one key this gets. Global, because a page is
        // printed from wherever it is being read — preview, edit mode, a
        // PDF's own context — and plain `p` is already two other things (the
        // pen, and `s p`'s PNG), neither of which a `Ctrl` can be mistaken for.
        reg(
            Global,
            vec![Chord {
                mods: Mods {
                    ctrl: true,
                    shift: false,
                    alt: false,
                },
                key: Key::P,
            }],
            Command::Print,
        );
        reg(
            Global,
            vec![Chord {
                mods: Mods {
                    ctrl: true,
                    shift: true,
                    alt: false,
                },
                key: Key::Z,
            }],
            Command::Redo,
        );
        // The look — the grade and the finish, never the crop or the marks —
        // copied off one picture and pasted onto another: `Ctrl`+`c`/`v` with
        // Shift, because the plain pair is the picture's and the clipboard's.
        // Global, so a paste from view mode opens edit mode onto the picture
        // it lands on.
        reg(
            Global,
            vec![Chord {
                mods: Mods {
                    ctrl: true,
                    shift: true,
                    alt: false,
                },
                key: Key::C,
            }],
            Command::CopyLook,
        );
        reg(
            Global,
            vec![Chord {
                mods: Mods {
                    ctrl: true,
                    shift: true,
                    alt: false,
                },
                key: Key::V,
            }],
            Command::PasteLook,
        );
        reg(
            Global,
            vec![Chord {
                mods: Mods {
                    ctrl: true,
                    shift: false,
                    alt: false,
                },
                key: Key::Y,
            }],
            Command::Redo,
        );

        // The annotation tools also live in View, and picking one from there is
        // what turns edit mode *on* — `Tab` is the toggle, not the only door.
        // Everything they shadow (`a`, `b`, `e`, `h`, `p`, `t`, `x`, `c`, `v`)
        // is unbound in view mode, so nothing is lost by it.
        for (key, cmd) in TOOL_KEYS {
            reg(View, vec![Chord::plain(*key)], *cmd);
        }
        // `n` reaches for the signature in hand; `N` makes another one — the
        // shifted-is-more-of-the-same pattern `r`/`R` already follows.
        reg(View, vec![Chord::shift(Key::N)], Command::AdoptSignature);

        // Saving is not a *mode*, it is what you do with the edits — and the
        // edits are just as visible in preview mode, which is the whole point
        // of preview mode showing them. So every save lives in View too, and
        // does nothing at all when there is no session behind it.
        //
        // The whole family is one letter and its modifiers, which is the point:
        // **lowercase is the easy path** (good defaults, a versioned name, no
        // questions) and **shift opens the settings** for the same save.
        // `Alt` swaps "the document" for "the frame I am looking at".
        reg(View, vec![Chord::shift(Key::S)], Command::SaveAs);
        reg(
            View,
            vec![Chord {
                mods: Mods {
                    ctrl: false,
                    shift: false,
                    alt: true,
                },
                key: Key::S,
            }],
            Command::SaveFrame,
        );
        reg(
            View,
            vec![Chord {
                mods: Mods {
                    ctrl: false,
                    shift: true,
                    alt: true,
                },
                key: Key::S,
            }],
            Command::SaveFrameAs,
        );
        // Overwriting in place lost `S` to the dialog, and `Ctrl`+`s` is what
        // every other application on the machine means by "write it over the
        // file I opened". Typing the source's own name into Save-as does the
        // same thing; this is the one-key form.
        reg(
            View,
            vec![Chord {
                mods: Mods {
                    ctrl: true,
                    shift: false,
                    alt: false,
                },
                key: Key::S,
            }],
            Command::SaveOverwrite,
        );

        // ── Edit, stacked on View (§5, §6 M4) ───────────────────────────────
        // Pushed only while edit mode is on, so every one of these shadows a
        // View binding for exactly as long as `Tab` says it should.
        for (key, cmd) in TOOL_KEYS {
            reg(Edit, vec![Chord::plain(*key)], *cmd);
        }
        reg(Edit, vec![Chord::shift(Key::N)], Command::AdoptSignature);
        reg(Edit, vec![Chord::plain(Key::G)], Command::GradePanel);
        // `u` is Undo in both contexts — one command whose meaning is "undo
        // the thing that is on screen", which in edit mode is an edit. The
        // redo and the Ctrl'd aliases are Global, registered above.
        reg(Edit, vec![Chord::plain(Key::U)], Command::Undo);
        // …and `U` redoes it, wherever `u` undid it.
        reg(Edit, vec![Chord::shift(Key::U)], Command::Redo);
        // The number row is the palette (§5), which is why `1`–`4` stop being
        // zoom levels in edit mode.
        for (i, key) in [
            Key::Num1,
            Key::Num2,
            Key::Num3,
            Key::Num4,
            Key::Num5,
            Key::Num6,
            Key::Num7,
            Key::Num8,
            Key::Num9,
        ]
        .into_iter()
        .enumerate()
        {
            reg(
                Edit,
                vec![Chord::plain(key)],
                [
                    Command::Color1,
                    Command::Color2,
                    Command::Color3,
                    Command::Color4,
                    Command::Color5,
                    Command::Color6,
                    Command::Color7,
                    Command::Color8,
                    Command::Color9,
                ][i],
            );
        }
        // `0` is the row's zero: in view mode it resets the *view*, and in edit
        // mode it resets the *edits*. One key, one meaning — "put this back the
        // way it was" — applied to whichever of the two you are looking at.
        reg(Edit, vec![Chord::plain(Key::Num0)], Command::ResetEdits);
        // Stroke size on `+`/`-`. §5 reserves `[`/`]` for transport, and §6
        // M4 says so explicitly; zoom keeps the wheel and double-click.
        reg(Edit, vec![Chord::plain(Key::Equals)], Command::WidthUp);
        reg(Edit, vec![Chord::shift(Key::Equals)], Command::WidthUp);
        reg(Edit, vec![Chord::plain(Key::Minus)], Command::WidthDown);
        reg(Edit, vec![Chord::plain(Key::Enter)], Command::Confirm);
        // The selected annotation, gone. Both keys, because which one deletes
        // "the thing that is selected" is a habit that differs by platform and
        // neither is bound to anything else in edit mode. (The text field
        // bypasses the keymap entirely while it is open, so Backspace still
        // erases a character.)
        reg(Edit, vec![Chord::plain(Key::Delete)], Command::DeleteAnnot);
        reg(
            Edit,
            vec![Chord::plain(Key::Backspace)],
            Command::DeleteAnnot,
        );
        // …and the *letters* too, for the same reason and a sharper one:
        // `d`/`D` are the trash and the deletion in view mode, and reaching
        // them mid-markup is how you throw away the file you were annotating
        // with a key you pressed meaning "get rid of that arrow". The one
        // deletion an edit-mode key may perform is the deletion of an edit;
        // `Tab` out first if it is the file you meant.
        reg(Edit, vec![Chord::plain(Key::D)], Command::DeleteAnnot);
        reg(Edit, vec![Chord::shift(Key::D)], Command::DeleteAnnot);
        // Rotate and flip (§6 M15). `r` turns the picture a quarter clockwise
        // and `R` turns it back, which costs view mode's `r`/`R` — the rename —
        // for exactly as long as edit mode is on. **The same reasoning as `d`
        // above, one notch milder**: mid-markup, `r` should not put a text field
        // over the picture asking for a new file name, and the letter it wants
        // is the letter every editor on the machine rotates with. `Tab` out
        // first if renaming is what you meant.
        //
        // The flips are shifted because the plain letters are already tools:
        // `h` is the highlighter and `v` is the hand, and neither may be taken
        // away from a strip you are drawing on. `H`/`V` were unbound.
        reg(Edit, vec![Chord::plain(Key::R)], Command::RotateCw);
        reg(Edit, vec![Chord::shift(Key::R)], Command::RotateCcw);
        reg(Edit, vec![Chord::shift(Key::H)], Command::FlipHorizontal);
        reg(Edit, vec![Chord::shift(Key::V)], Command::FlipVertical);
        // **`w` is the white balance** while edit mode is on: the pipette, as
        // the color section's button arms it. View mode's `w` is the section
        // plane, which is a model's alone, so on a model the router hands the
        // key straight back to it (`App::pick_white_key`) and nothing is lost.
        reg(Edit, vec![Chord::plain(Key::W)], Command::PickWhite);
        // **The clipping warnings are `C`**, for clipping. `j` is what other
        // editors use, and it is the shuttle here, reserved in every context;
        // every plain letter in edit mode is spoken for, and `C` was free.
        reg(Edit, vec![Chord::shift(Key::C)], Command::ToggleClipping);
        // The arrows drive the grade panel while it is open and fall through
        // to their View meanings when it is not (the router decides).
        reg(Edit, vec![Chord::plain(Key::ArrowUp)], Command::GradePrev);
        reg(Edit, vec![Chord::plain(Key::ArrowDown)], Command::GradeNext);
        reg(Edit, vec![Chord::plain(Key::ArrowLeft)], Command::GradeLess);
        reg(
            Edit,
            vec![Chord::plain(Key::ArrowRight)],
            Command::GradeMore,
        );
        // Crop by keyboard, delightvideo's frame mode verbatim (§7.3 there):
        // an arrow cuts that edge, `Alt` grows it back out, `Shift` makes the
        // step 1 px and `Ctrl` 100 px. The plain arrows carry the 10 px step
        // through the grade commands above — with the crop tool in hand those
        // four route here first, and with it put away they mean what they
        // always meant. The modified forms need bindings of their own, and
        // fall back to their old meanings the same way (`router::execute`).
        for (key, cmd) in [
            (Key::ArrowUp, Command::CropTop),
            (Key::ArrowDown, Command::CropBottom),
            (Key::ArrowLeft, Command::CropLeft),
            (Key::ArrowRight, Command::CropRight),
        ] {
            for mods in [
                Mods {
                    ctrl: false,
                    shift: true,
                    alt: false,
                },
                Mods {
                    ctrl: true,
                    shift: false,
                    alt: false,
                },
                Mods {
                    ctrl: false,
                    shift: false,
                    alt: true,
                },
                Mods {
                    ctrl: false,
                    shift: true,
                    alt: true,
                },
                Mods {
                    ctrl: true,
                    shift: false,
                    alt: true,
                },
            ] {
                reg(Edit, vec![Chord { mods, key }], cmd);
            }
        }
        // The straighten (the crop tool's ruler). `[`/`]` would be the
        // natural pair and are transport's in every context (§5), so the
        // angle moves on `,`/`.` — the frame steps, which a still has no
        // frames for — a tenth of a degree, and `<`/`>` a whole one, the way
        // the skip is the step's shift. They fall back to the frame steps
        // whenever the crop tool is not in hand on a still
        // (`router::execute`). The level is `\`: the slanted stroke it is
        // there to set straight, and a key nothing else wants.
        for (key, cmd) in [
            (Key::Comma, Command::StraightenLess),
            (Key::Period, Command::StraightenMore),
        ] {
            reg(Edit, vec![Chord::plain(key)], cmd);
            reg(Edit, vec![Chord::shift(key)], cmd);
        }
        reg(Edit, vec![Chord::plain(Key::Backslash)], Command::Level);
        // **`/` picks what `,`/`.` move**: the turn, the vertical keystone or
        // the horizontal one, round and round. `Tab` is edit mode's own
        // toggle and `;` the cut's, so neither could be; `/` was free in edit
        // mode (`?` is `Shift`+`/`, and Global's), and it sits right of `.`,
        // so the hand that steps the value is already on it.
        reg(
            Edit,
            vec![Chord::plain(Key::Slash)],
            Command::StraightenAxis,
        );
        // **The aspect lock is `X`.** Every plain letter in edit mode is
        // spoken for — `x` itself is the pixelate — and `X` was free: it was
        // the old cut, retired when the cut became `;`/`'`. It is the crop
        // tool's alone and says so when the tool is down (`App::execute`).
        reg(Edit, vec![Chord::shift(Key::X)], Command::CropLock);
        // Video trim (§5, §6 M5). `i` shadows the info panel — it only exists
        // while edit mode is on, which is exactly what §5's "shadows info
        // panel — context wins" note means. `o` is safe to be the out point
        // now that OpenWith is gone: the old danger was the *pair* — mistake
        // the mode and `o` launched an external application.
        //
        // The cut pair sits just right of `l`, the same neighborhood
        // delightvideo keeps its playhead surgery in: `;` drops (or moves) the
        // start mark, `'` commits the range at the playhead, Esc abandons it.
        // Two keys rather than the old two-press `X` because an explicit start
        // can be *re-pressed* to move the mark, where a toggle could only
        // commit whatever range the first press happened to leave behind.
        reg(Edit, vec![Chord::plain(Key::I)], Command::SetIn);
        reg(Edit, vec![Chord::plain(Key::O)], Command::SetOut);
        reg(Edit, vec![Chord::plain(Key::Semicolon)], Command::CutStart);
        reg(Edit, vec![Chord::plain(Key::Quote)], Command::CutEnd);
        reg(Edit, vec![Chord::shift(Key::S)], Command::SaveAs);
        reg(
            Edit,
            vec![Chord {
                mods: Mods {
                    ctrl: false,
                    shift: false,
                    alt: true,
                },
                key: Key::S,
            }],
            Command::SaveFrame,
        );
        reg(
            Edit,
            vec![Chord {
                mods: Mods {
                    ctrl: false,
                    shift: true,
                    alt: true,
                },
                key: Key::S,
            }],
            Command::SaveFrameAs,
        );
        reg(
            Edit,
            vec![Chord {
                mods: Mods {
                    ctrl: true,
                    shift: false,
                    alt: false,
                },
                key: Key::S,
            }],
            Command::SaveOverwrite,
        );

        // The `s` family, in both contexts for the same reason the modifier
        // saves above are: a save is what you do with the edits, and the edits
        // are as visible in preview mode as in edit mode.
        for context in [View, Edit] {
            for (key, cmd) in SAVE_CHORDS {
                reg(
                    context,
                    vec![Chord::plain(Key::S), Chord::plain(*key)],
                    *cmd,
                );
            }
            for (key, cmd) in SAVE_CHORDS_SHIFTED {
                reg(
                    context,
                    vec![Chord::plain(Key::S), Chord::shift(*key)],
                    *cmd,
                );
            }
        }

        // ── Grade, stacked on Edit ──────────────────────────────────────────
        // The panel's keys, delightvideo's panel grammar. The arrows are
        // Edit's (`GradePrev` and the rest), because they mean the crop when
        // the crop tool is in hand; everything here means the panel and only
        // the panel. `\` compares, held or tapped: it is Edit's level
        // everywhere else, and the panel and the crop tool are never up at
        // once (`App::set_tool`), so here it only shadows the level's way
        // into the crop tool. Space stays Global's — a remapper that makes
        // it a layer key never delivers a held one. The page keys walk the
        // panel's sections rather than the folder.
        reg(
            Grade,
            vec![Chord::plain(Key::Backslash)],
            Command::GradeCompare,
        );
        reg(
            Grade,
            vec![Chord::plain(Key::PageUp)],
            Command::GradeSectionPrev,
        );
        reg(
            Grade,
            vec![Chord::plain(Key::PageDown)],
            Command::GradeSectionNext,
        );
        reg(Grade, vec![Chord::plain(Key::Home)], Command::GradeFirst);
        reg(Grade, vec![Chord::plain(Key::End)], Command::GradeLast);
        reg(Grade, vec![Chord::plain(Key::Enter)], Command::GradeType);
        reg(Grade, vec![Chord::plain(Key::Num0)], Command::GradeReset);
        reg(
            Grade,
            vec![Chord::plain(Key::Backspace)],
            Command::GradeResetRow,
        );
        reg(
            Grade,
            vec![Chord::plain(Key::Delete)],
            Command::GradeResetRow,
        );
        // With the panel open the look is the thing in hand, so the plain
        // clipboard pair carries it too — Ctrl+c still does what it does
        // everywhere else as well (`App::execute`).
        for (key, cmd) in [(Key::C, Command::CopyLook), (Key::V, Command::PasteLook)] {
            reg(
                Grade,
                vec![Chord {
                    mods: Mods {
                        ctrl: true,
                        shift: false,
                        alt: false,
                    },
                    key,
                }],
                cmd,
            );
        }

        // ── Pdf, stacked on View (§5) ───────────────────────────────────────
        reg(Pdf, vec![Chord::plain(Key::ArrowUp)], Command::PageUp);
        reg(Pdf, vec![Chord::plain(Key::ArrowDown)], Command::PageDown);
        reg(Pdf, vec![Chord::plain(Key::PageUp)], Command::PageUp);
        reg(Pdf, vec![Chord::plain(Key::PageDown)], Command::PageDown);
        // Home/End are the document's ends here; in the plain view they are
        // the folder's — the same distinction every document reader makes.
        reg(Pdf, vec![Chord::plain(Key::Home)], Command::PageFirst);
        reg(Pdf, vec![Chord::plain(Key::End)], Command::PageLast);
        // The text layer: find, and the selection's own copy and select-all.
        // Ctrl+c with nothing selected still does what it does everywhere
        // else (`App::copy_text`).
        reg(Pdf, vec![Chord::plain(Key::Slash)], Command::Find);
        for (key, cmd) in [
            (Key::F, Command::Find),
            (Key::C, Command::CopyText),
            (Key::A, Command::SelectAll),
        ] {
            reg(
                Pdf,
                vec![Chord {
                    mods: Mods {
                        ctrl: true,
                        shift: false,
                        alt: false,
                    },
                    key,
                }],
                cmd,
            );
        }

        km
    }

    /// Load `~/.config/delightviewer/keymap.toml` over the defaults. A missing
    /// file is the normal case and is not a warning.
    pub fn user_overrides_path() -> Option<std::path::PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config"))
            })?;
        Some(base.join("delightviewer").join("keymap.toml"))
    }

    /// Apply user overrides from `keymap.toml`. Each `[context]` table maps a
    /// chord string ("ctrl+s", "g g") to a command name. Returns
    /// human-readable warnings for every rejected line; valid lines replace
    /// the default binding for that sequence in that context.
    pub fn apply_overrides(&mut self, toml_text: &str) -> Vec<String> {
        let mut warnings = Vec::new();
        let doc = match parse_toml_tables(toml_text) {
            Ok(d) => d,
            Err(e) => return vec![format!("keymap.toml: {e}")],
        };
        for (ctx_name, bindings) in doc {
            let Some(context) = Context::from_name(&ctx_name) else {
                warnings.push(format!("keymap.toml: unknown context [{ctx_name}]"));
                continue;
            };
            for (chord_str, cmd_name) in bindings {
                let Some(cmd) = Command::from_name(&cmd_name) else {
                    warnings.push(format!("keymap.toml: unknown command '{cmd_name}'"));
                    continue;
                };
                match parse_sequence(&chord_str) {
                    Ok(seq) => {
                        self.unregister(context, &seq);
                        if let Err(e) = self.register(context, seq, cmd) {
                            warnings.push(format!("keymap.toml: {ctx_name}.{chord_str}: {e}"));
                        }
                    }
                    Err(e) => warnings.push(format!("keymap.toml: {e}")),
                }
            }
        }
        warnings
    }
}

/// A deliberately tiny TOML reader for exactly the shape `keymap.toml` has:
/// `[context]` headers over `"chord" = "command"` lines, `#` comments.
///
/// delightvideo pulls in the `toml` crate for this; the viewer's whole config
/// surface is this one file with this one shape, and the project rule is the
/// zero-dependency option unless rewriting is impractical. Anything that is
/// not a header or a string pair is reported as a warning rather than
/// silently ignored, so a typo is visible.
type TomlTables = Vec<(String, Vec<(String, String)>)>;

fn parse_toml_tables(text: &str) -> Result<TomlTables, String> {
    let mut out: TomlTables = Vec::new();
    let mut current: Option<usize> = None;
    for (n, raw) in text.lines().enumerate() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            let name = rest
                .strip_suffix(']')
                .ok_or_else(|| format!("line {}: unterminated [table]", n + 1))?;
            out.push((name.trim().to_string(), Vec::new()));
            current = Some(out.len() - 1);
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("line {}: expected `key = value`", n + 1));
        };
        let Some(idx) = current else {
            return Err(format!("line {}: binding outside any [context]", n + 1));
        };
        out[idx]
            .1
            .push((unquote(key.trim()), unquote(value.trim())));
    }
    Ok(out)
}

/// Strip a trailing `#` comment, respecting double quotes so a chord like
/// `"#"` survives.
fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    for (i, c) in line.char_indices() {
        match c {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..i],
            _ => {}
        }
    }
    line
}

fn unquote(s: &str) -> String {
    s.trim().trim_matches(|c| c == '"' || c == '\'').to_string()
}

/// Parse "ctrl+s" / "g g" style chord sequences.
pub fn parse_sequence(s: &str) -> Result<Vec<Chord>, KeymapError> {
    let seq: Result<Vec<Chord>, _> = s.split_whitespace().map(parse_chord).collect();
    let seq = seq?;
    if seq.is_empty() {
        return Err(KeymapError::BadChord(s.to_string()));
    }
    Ok(seq)
}

fn parse_chord(s: &str) -> Result<Chord, KeymapError> {
    let mut mods = Mods::NONE;
    let mut key: Option<Key> = None;
    // `+` is both the modifier separator and a key name. Two empty trailing
    // fields is the unambiguous signature of the key ("+" → ["", ""],
    // "ctrl++" → ["ctrl", "", ""]); one is a trailing separator, i.e. a typo.
    let mut parts: Vec<&str> = s.split('+').collect();
    if parts.len() >= 2 && parts[parts.len() - 1].is_empty() && parts[parts.len() - 2].is_empty() {
        parts.truncate(parts.len() - 2);
        parts.push("+");
    }
    for part in parts {
        // Modifier names are matched case-insensitively; the key itself is
        // **not**, because `G` has to mean Shift+G (the viewer binds both `g`
        // and `G`, so folding them together would lose one).
        match part.to_ascii_lowercase().as_str() {
            "ctrl" => mods.ctrl = true,
            "shift" => mods.shift = true,
            "alt" => mods.alt = true,
            _ => {
                if key.is_some() {
                    return Err(KeymapError::BadChord(s.to_string()));
                }
                let (k, implied_shift) =
                    parse_key(part).ok_or_else(|| KeymapError::BadChord(s.to_string()))?;
                if implied_shift {
                    mods.shift = true;
                }
                key = Some(k);
            }
        }
    }
    let key = key.ok_or_else(|| KeymapError::BadChord(s.to_string()))?;
    Ok(Chord { mods, key })
}

/// Key-name → key, with `true` when the name implies Shift (e.g. "{" = Shift+[).
fn parse_key(name: &str) -> Option<(Key, bool)> {
    let lowered = name.to_ascii_lowercase();
    let named = match lowered.as_str() {
        "space" => Key::Space,
        "tab" => Key::Tab,
        "enter" => Key::Enter,
        "esc" | "escape" => Key::Escape,
        "up" => Key::ArrowUp,
        "down" => Key::ArrowDown,
        "left" => Key::ArrowLeft,
        "right" => Key::ArrowRight,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        _ => {
            let mut chars = name.chars();
            let (c, rest) = (chars.next()?, chars.next());
            if rest.is_some() {
                // Multi-char: F-keys ("f11") via egui's own name parser.
                return Key::from_name(&name.to_ascii_uppercase()).map(|k| (k, false));
            }
            return char_to_key(c);
        }
    };
    Some((named, false))
}

fn char_to_key(c: char) -> Option<(Key, bool)> {
    let shifted = |k| Some((k, true));
    let plain = |k| Some((k, false));
    match c {
        'a'..='z' => plain(Key::from_name(&c.to_ascii_uppercase().to_string())?),
        'A'..='Z' => shifted(Key::from_name(&c.to_string())?),
        '0'..='9' => plain(Key::from_name(&c.to_string())?),
        '[' => plain(Key::OpenBracket),
        ']' => plain(Key::CloseBracket),
        '{' => shifted(Key::OpenBracket),
        '}' => shifted(Key::CloseBracket),
        ';' => plain(Key::Semicolon),
        ':' => shifted(Key::Semicolon),
        '\'' => plain(Key::Quote),
        ',' => plain(Key::Comma),
        '.' => plain(Key::Period),
        '<' => shifted(Key::Comma),
        '>' => shifted(Key::Period),
        '/' => plain(Key::Slash),
        '?' => shifted(Key::Slash),
        '\\' => plain(Key::Backslash),
        '`' => plain(Key::Backtick),
        '-' => plain(Key::Minus),
        '=' => plain(Key::Equals),
        '+' => shifted(Key::Equals),
        '(' => shifted(Key::Num9),
        ')' => shifted(Key::Num0),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_table_constructs() {
        // A panic here means a default binding violates the table's own rules.
        let km = Keymap::default_bindings();
        assert!(matches!(
            km.lookup(&[Context::Global], &[], Chord::plain(Key::Q)),
            Lookup::Match(Command::Quit)
        ));
        assert!(matches!(
            km.lookup(&[Context::View, Context::Global], &[], Chord::plain(Key::I)),
            Lookup::Match(Command::ToggleInfo)
        ));
    }

    /// §5's hard rule: `j k l [ ]` belong to transport in every context, so a
    /// View/Edit/Pdf binding of one is a registration error, not a warning.
    #[test]
    fn reserved_transport_keys_rejected_outside_global() {
        let mut km = Keymap::default();
        for key in RESERVED_TRANSPORT_KEYS {
            for ctx in [Context::View, Context::Edit, Context::Pdf] {
                let err = km.register(ctx, vec![Chord::plain(*key)], Command::Undo);
                assert!(
                    matches!(err, Err(KeymapError::ReservedKey(_))),
                    "{ctx:?} {key:?} was allowed to bind a reserved transport key"
                );
                // Shifted forms go with them ({ } J K L).
                let err = km.register(ctx, vec![Chord::shift(*key)], Command::Undo);
                assert!(matches!(err, Err(KeymapError::ReservedKey(_))));
                // …but a *continuation* is allowed, and has to be: with a
                // prefix pending, the transport never sees the key at all —
                // which is what lets `s j` be the JPEG chord.
                km.register(
                    ctx,
                    vec![Chord::plain(Key::G), Chord::plain(*key)],
                    Command::Undo,
                )
                .expect("a continuation is not a transport press");
            }
            // Global is the one place they are allowed.
            km.register(
                Context::Global,
                vec![Chord::plain(*key)],
                Command::PlayPause,
            )
            .expect("global transport binding must be allowed");
        }
    }

    /// The same rule has to survive the user's config file.
    #[test]
    fn user_overrides_cannot_steal_a_transport_key() {
        let mut km = Keymap::default_bindings();
        let warnings = km.apply_overrides("[view]\n\"j\" = \"next-sibling\"\n");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("reserved"), "{warnings:?}");
        assert_eq!(
            km.lookup(&[Context::View, Context::Global], &[], Chord::plain(Key::J)),
            Lookup::Match(Command::ShuttleReverse)
        );
    }

    #[test]
    fn chord_prefix_lookup() {
        let mut km = Keymap::default();
        let g = Chord::plain(Key::G);
        km.register(Context::View, vec![g, g], Command::FirstSibling)
            .expect("register");
        let ctxs = [Context::View, Context::Global];
        assert_eq!(km.lookup(&ctxs, &[], g), Lookup::Prefix);
        assert_eq!(
            km.lookup(&ctxs, &[g], g),
            Lookup::Match(Command::FirstSibling)
        );
        assert_eq!(km.lookup(&ctxs, &[g], Chord::plain(Key::Q)), Lookup::None);
    }

    /// `g` reaches the grade panel from view mode — the door `c` already is
    /// for the crop — and the folder's ends moved to Home/End to pay for it.
    #[test]
    fn g_grades_from_view_mode_and_home_end_take_over_the_folder_ends() {
        let km = Keymap::default_bindings();
        let view = [Context::View, Context::Global];
        assert_eq!(
            km.lookup(&view, &[], Chord::plain(Key::G)),
            Lookup::Match(Command::GradePanel)
        );
        assert_eq!(
            km.lookup(&view, &[], Chord::plain(Key::Home)),
            Lookup::Match(Command::FirstSibling)
        );
        assert_eq!(
            km.lookup(&view, &[], Chord::plain(Key::End)),
            Lookup::Match(Command::LastSibling)
        );
        // …and a PDF still steals Home/End for its own pages.
        let pdf = [Context::Pdf, Context::View, Context::Global];
        assert_eq!(
            km.lookup(&pdf, &[], Chord::plain(Key::Home)),
            Lookup::Match(Command::PageFirst)
        );
    }

    /// `?` is bound however the compositor spells it.
    #[test]
    fn every_spelling_of_question_mark_opens_the_help() {
        let km = Keymap::default_bindings();
        for chord in [
            Chord::shift(Key::Slash),
            Chord::plain(Key::Questionmark),
            Chord::shift(Key::Questionmark),
        ] {
            assert_eq!(
                km.lookup(&[Context::Global], &[], chord),
                Lookup::Match(Command::Help),
                "{chord:?}"
            );
        }
    }

    /// **`w` cuts and `W` turns the cut around** (2026-08-08) — the shift of a
    /// key doing the same thing to the same object, and both of them View-only
    /// so `w` in edit mode is still whatever edit mode says it is.
    #[test]
    fn the_section_keys_are_a_letter_and_its_shift() {
        let km = Keymap::default_bindings();
        let view = [Context::View, Context::Global];
        assert_eq!(
            km.lookup(&view, &[], Chord::plain(Key::W)),
            Lookup::Match(Command::SectionPlane)
        );
        assert_eq!(
            km.lookup(&view, &[], Chord::shift(Key::W)),
            Lookup::Match(Command::FlipSection)
        );
        // …and the help sheet is where a key nobody has heard of is learned,
        // so both rows have to be on it.
        assert_eq!(
            km.binding_label(Command::SectionPlane).as_deref(),
            Some("w")
        );
        assert_eq!(km.binding_label(Command::FlipSection).as_deref(), Some("W"));
    }

    /// The other pair the same grammar makes: `i` is the info bar and `I` is
    /// the whole table behind it, which is the same object at the other length.
    /// Both have to reach the help sheet, or the long form is a key nobody
    /// could find out about.
    #[test]
    fn the_info_keys_are_a_letter_and_its_shift() {
        let km = Keymap::default_bindings();
        let view = [Context::View, Context::Global];
        assert_eq!(
            km.lookup(&view, &[], Chord::plain(Key::I)),
            Lookup::Match(Command::ToggleInfo)
        );
        assert_eq!(
            km.lookup(&view, &[], Chord::shift(Key::I)),
            Lookup::Match(Command::ToggleDetails)
        );
        assert_eq!(km.binding_label(Command::ToggleInfo).as_deref(), Some("i"));
        assert_eq!(
            km.binding_label(Command::ToggleDetails).as_deref(),
            Some("I")
        );
    }

    /// Up and down are the volume, plainly — the axis left/right does not use.
    /// The shifted forms stay bound globally for the contexts where the plain
    /// arrows already mean something (a PDF's pages, the grade panel's rows),
    /// but the help sheet teaches the easy one.
    #[test]
    fn the_arrows_are_the_volume_and_the_help_teaches_the_unshifted_form() {
        let km = Keymap::default_bindings();
        let view = [Context::View, Context::Global];
        assert_eq!(
            km.lookup(&view, &[], Chord::plain(Key::ArrowUp)),
            Lookup::Match(Command::VolumeUp)
        );
        assert_eq!(
            km.lookup(&view, &[], Chord::plain(Key::ArrowDown)),
            Lookup::Match(Command::VolumeDown)
        );
        assert_eq!(km.binding_label(Command::VolumeUp).as_deref(), Some("⏶"));
        // A PDF still owns them for its pages, which is why the shifted pair
        // has to keep existing.
        let pdf = [Context::Pdf, Context::View, Context::Global];
        assert_eq!(
            km.lookup(&pdf, &[], Chord::plain(Key::ArrowUp)),
            Lookup::Match(Command::PageUp)
        );
        assert_eq!(
            km.lookup(&pdf, &[], Chord::shift(Key::ArrowUp)),
            Lookup::Match(Command::VolumeUp)
        );
    }

    /// The crop nudge: an arrow with any of the three modifiers is a crop
    /// command in edit mode, and untouched everywhere else.
    #[test]
    fn modified_arrows_crop_in_edit_mode_only() {
        let km = Keymap::default_bindings();
        let edit = [Context::Edit, Context::View, Context::Global];
        let view = [Context::View, Context::Global];
        assert_eq!(
            km.lookup(&edit, &[], Chord::shift(Key::ArrowUp)),
            Lookup::Match(Command::CropTop)
        );
        assert_eq!(
            km.lookup(
                &edit,
                &[],
                Chord {
                    mods: Mods {
                        ctrl: false,
                        shift: false,
                        alt: true
                    },
                    key: Key::ArrowRight
                }
            ),
            Lookup::Match(Command::CropRight)
        );
        // Outside edit mode Shift+↑ is still the volume.
        assert_eq!(
            km.lookup(&view, &[], Chord::shift(Key::ArrowUp)),
            Lookup::Match(Command::VolumeUp)
        );
    }

    #[test]
    fn specific_context_wins() {
        let mut km = Keymap::default();
        km.register(Context::Global, vec![Chord::plain(Key::I)], Command::Quit)
            .expect("register");
        km.register(
            Context::View,
            vec![Chord::plain(Key::I)],
            Command::ToggleInfo,
        )
        .expect("register");
        assert_eq!(
            km.lookup(&[Context::View, Context::Global], &[], Chord::plain(Key::I)),
            Lookup::Match(Command::ToggleInfo)
        );
        // …and the general binding is still what a bare Global stack sees.
        assert_eq!(
            km.lookup(&[Context::Global], &[], Chord::plain(Key::I)),
            Lookup::Match(Command::Quit)
        );
    }

    #[test]
    fn overrides_replace_defaults_and_warn_on_junk() {
        let mut km = Keymap::default_bindings();
        let warnings = km.apply_overrides(
            r#"
            [global]
            "ctrl+q" = "quit"
            "x" = "toggle-info"      # a brand-new binding
            "bogus++" = "quit"
            "z" = "not-a-command"
            [nonsense]
            "a" = "quit"
            "#,
        );
        assert_eq!(warnings.len(), 3, "warnings: {warnings:?}");
        assert_eq!(
            km.lookup(&[Context::Global], &[], Chord::plain(Key::X)),
            Lookup::Match(Command::ToggleInfo)
        );
        let seq = parse_sequence("ctrl+q").expect("parse");
        assert_eq!(
            km.lookup(&[Context::Global], &[], seq[0]),
            Lookup::Match(Command::Quit)
        );
    }

    /// A rebind must *replace* the default rather than collide with it.
    #[test]
    fn a_rebind_replaces_rather_than_conflicts() {
        let mut km = Keymap::default_bindings();
        let warnings = km.apply_overrides("[view]\n\"i\" = \"rename\"\n");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            km.lookup(&[Context::View, Context::Global], &[], Chord::plain(Key::I)),
            Lookup::Match(Command::Rename)
        );
    }

    /// The help's modifier weight is summed over every chord of a binding; a
    /// user binding of sixty heavy chords used to overflow it.
    #[test]
    fn a_long_user_binding_still_gets_a_label() {
        let mut km = Keymap::default_bindings();
        let seq = vec!["ctrl+alt+shift+x"; 60].join(" ");
        let warnings = km.apply_overrides(&format!("[view]\n\"{seq}\" = \"quit\"\n"));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(km.binding_label(Command::Quit).is_some());
    }

    /// Whatever `keymap.toml` holds, reading it returns, and the keymap it
    /// leaves can still be looked up and labeled.
    #[test]
    fn corrupt_keymaps() {
        let seeds = vec![
            "# mine\n[global]\n\"ctrl+q\" = \"quit\"\n\"?\" = \"toggle-help\"\n\
             [view]\n\"g g\" = \"first-file\"\n\"shift+right\" = \"next-file\"\n\
             \"f11\" = \"toggle-fullscreen\"\n[edit]\n\"ctrl++\" = \"zoom-in\"\n\
             [pdf]\n\"{\" = \"prev-page\"\n[grade]\n\"\\\\\" = \"undo\"\n"
                .as_bytes()
                .to_vec(),
            "[view]\n\"i\" = \"rename\" # why not\n\"ctrl+alt+shift+x y z\" = \"quit\"\n"
                .as_bytes()
                .to_vec(),
        ];
        crate::corrupt::fuzz("keymaps", 1500, seeds, true, |bytes| {
            let text = String::from_utf8_lossy(bytes);
            let mut km = Keymap::default_bindings();
            let _ = km.apply_overrides(&text);
            for cmd in Command::ALL {
                let _ = km.binding_label(*cmd);
            }
            let contexts = [
                Context::Grade,
                Context::Edit,
                Context::Pdf,
                Context::View,
                Context::Global,
            ];
            for line in text.lines() {
                let Some((key, _)) = line.split_once('=') else {
                    continue;
                };
                if let Ok(seq) = parse_sequence(&unquote(key)) {
                    let (last, pending) = seq.split_last().expect("a sequence has a chord");
                    let _ = km.lookup(&contexts, pending, *last);
                    for chord in &seq {
                        let _ = chord.label();
                    }
                }
            }
        });
    }

    #[test]
    fn comments_and_quoting_survive_the_toml_reader() {
        let doc =
            parse_toml_tables("# top\n[view]\n\"i\" = \"rename\" # why not\n").expect("parse");
        assert_eq!(
            doc,
            vec![("view".into(), vec![("i".into(), "rename".into())])]
        );
        assert!(parse_toml_tables("[view\n").is_err());
        assert!(parse_toml_tables("\"i\" = \"rename\"\n").is_err());
    }

    #[test]
    fn chord_labels() {
        assert_eq!(Chord::shift(Key::Slash).label(), "?");
        assert_eq!(
            parse_sequence("ctrl+k").expect("parse")[0].label(),
            "Ctrl+k"
        );
        assert_eq!(Chord::plain(Key::ArrowLeft).label(), "⏴");
        assert_eq!(Chord::plain(Key::Escape).label(), "Esc");
    }

    /// The label is the key you press: lowercase unshifted, and the capital is
    /// itself the Shift rather than a prefix in front of one.
    #[test]
    fn letters_are_labeled_in_the_case_they_are_typed() {
        assert_eq!(Chord::plain(Key::S).label(), "s");
        assert_eq!(Chord::shift(Key::S).label(), "S");
        assert_eq!(parse_sequence("alt+s").expect("parse")[0].label(), "Alt+s");
        // Named keys keep their names — `Tab` is not a letter.
        assert_eq!(Chord::plain(Key::Tab).label(), "Tab");
        assert_eq!(Chord::shift(Key::Tab).label(), "Shift+Tab");
        assert_eq!(Chord::plain(Key::Num1).label(), "1");
        // …and the whole help sheet, in the case it teaches.
        let km = Keymap::default_bindings();
        // The save family: lowercase is the easy path, shift opens the
        // settings for the same save, and Alt swaps the document for the frame.
        assert_eq!(km.binding_label(Command::Save).as_deref(), Some("s s"));
        assert_eq!(km.binding_label(Command::SaveAs).as_deref(), Some("S"));
        assert_eq!(
            km.binding_label(Command::SaveFrame).as_deref(),
            Some("Alt+s")
        );
        assert_eq!(
            km.binding_label(Command::SaveFrameAs).as_deref(),
            Some("Alt+S")
        );
        assert_eq!(
            km.binding_label(Command::SaveOverwrite).as_deref(),
            Some("Ctrl+s")
        );
        assert_eq!(km.binding_label(Command::Print).as_deref(), Some("Ctrl+p"));
    }

    /// `Ctrl`+`p` prints from every context a document can be read in, and
    /// takes nothing from the plain `p` it shares a key with.
    #[test]
    fn ctrl_p_prints_everywhere_and_plain_p_is_untouched() {
        let km = Keymap::default_bindings();
        let ctrl_p = Chord {
            mods: Mods {
                ctrl: true,
                shift: false,
                alt: false,
            },
            key: Key::P,
        };
        for ctxs in [
            vec![Context::View, Context::Global],
            vec![Context::Edit, Context::View, Context::Global],
            vec![Context::Pdf, Context::View, Context::Global],
            vec![Context::Edit, Context::Pdf, Context::View, Context::Global],
        ] {
            assert_eq!(
                km.lookup(&ctxs, &[], ctrl_p),
                Lookup::Match(Command::Print),
                "{ctxs:?}"
            );
            assert_eq!(
                km.lookup(&ctxs, &[], Chord::plain(Key::P)),
                Lookup::Match(Command::ToolPen),
                "{ctxs:?}"
            );
        }
    }

    /// `z` is fit-to-window with no argument about it, whatever `0` is busy
    /// meaning — and PgUp/PgDn walk the folder ten at a time.
    #[test]
    fn the_zoom_reset_and_the_folder_pages_have_keys_of_their_own() {
        let km = Keymap::default_bindings();
        let view = [Context::View, Context::Global];
        assert_eq!(
            km.lookup(&view, &[], Chord::plain(Key::Z)),
            Lookup::Match(Command::ZoomFit)
        );
        assert_eq!(
            km.lookup(&view, &[], Chord::plain(Key::PageDown)),
            Lookup::Match(Command::JumpForward)
        );
        assert_eq!(
            km.lookup(&view, &[], Chord::plain(Key::PageUp)),
            Lookup::Match(Command::JumpBack)
        );
        // …and a document still pages through itself.
        let pdf = [Context::Pdf, Context::View, Context::Global];
        assert_eq!(
            km.lookup(&pdf, &[], Chord::plain(Key::PageDown)),
            Lookup::Match(Command::PageDown)
        );
    }

    #[test]
    fn parse_chord_strings() {
        assert_eq!(
            parse_sequence("g g").expect("parse"),
            vec![Chord::plain(Key::G), Chord::plain(Key::G)]
        );
        assert_eq!(
            parse_sequence("G").expect("parse"),
            vec![Chord::shift(Key::G)]
        );
        assert_eq!(
            parse_sequence("+").expect("parse"),
            vec![Chord::shift(Key::Equals)]
        );
        assert!(parse_sequence("").is_err());
        assert!(parse_sequence("ctrl+").is_err());
    }

    /// A tool key works from view mode as well as from edit mode — that is
    /// what lets `a` be the way *into* edit mode rather than something you can
    /// only press once you are already there.
    /// **`b` is a tool letter again.** The background cycle it borrowed in §6
    /// M12 moved to `Space` (which is where "how is this shown" now lives for
    /// everything, models included), so the loop that registers the tools has
    /// no exception in it any more and neither does this test.
    #[test]
    fn a_tool_key_is_bound_in_both_view_and_edit() {
        let km = Keymap::default_bindings();
        for (key, cmd) in TOOL_KEYS {
            for ctxs in [
                vec![Context::View, Context::Global],
                vec![Context::Edit, Context::View, Context::Global],
            ] {
                assert_eq!(
                    km.lookup(&ctxs, &[], Chord::plain(*key)),
                    Lookup::Match(*cmd),
                    "{key:?} in {ctxs:?}"
                );
            }
        }
    }

    /// **The skip is the step's shift, and `L` is the loop.** The two facts
    /// are one change: `L` could only become the loop once the skip had a
    /// better home than "the shifted shuttle key", and `,`/`.` are where a
    /// bigger version of the same motion belongs.
    #[test]
    fn the_skips_are_the_shifted_frame_steps_and_l_loops() {
        let km = Keymap::default_bindings();
        let g = [Context::Global];
        assert_eq!(
            km.lookup(&g, &[], Chord::shift(Key::Comma)),
            Lookup::Match(Command::SkipBack)
        );
        assert_eq!(
            km.lookup(&g, &[], Chord::shift(Key::Period)),
            Lookup::Match(Command::SkipForward)
        );
        // …and the help teaches them as the symbols on the keys.
        assert_eq!(km.binding_label(Command::SkipForward).as_deref(), Some(">"));
        assert_eq!(
            km.lookup(&g, &[], Chord::shift(Key::L)),
            Lookup::Match(Command::ToggleLoop)
        );
        // The unshifted ladder is untouched by all of it.
        assert_eq!(
            km.lookup(&g, &[], Chord::plain(Key::L)),
            Lookup::Match(Command::ShuttleForward)
        );
        assert_eq!(
            km.lookup(&g, &[], Chord::plain(Key::Period)),
            Lookup::Match(Command::StepForward)
        );
    }

    /// The straighten's keys (the crop tool's ruler): `\` arms the level,
    /// `,`/`.` turn a tenth of a degree and `<`/`>` a whole one — in edit
    /// mode only, where the router hands them back to the frame steps they
    /// shadow whenever the crop tool is not in hand. `[`/`]` stay transport's.
    #[test]
    fn the_straighten_keys_shadow_the_frame_steps_in_edit_mode_only() {
        let km = Keymap::default_bindings();
        let edit = [Context::Edit, Context::View, Context::Global];
        let view = [Context::View, Context::Global];
        assert_eq!(
            km.lookup(&edit, &[], Chord::plain(Key::Backslash)),
            Lookup::Match(Command::Level)
        );
        for (chord, cmd) in [
            (Chord::plain(Key::Comma), Command::StraightenLess),
            (Chord::shift(Key::Comma), Command::StraightenLess),
            (Chord::plain(Key::Period), Command::StraightenMore),
            (Chord::shift(Key::Period), Command::StraightenMore),
        ] {
            assert_eq!(km.lookup(&edit, &[], chord), Lookup::Match(cmd));
        }
        assert_eq!(
            km.lookup(&view, &[], Chord::plain(Key::Comma)),
            Lookup::Match(Command::StepBack)
        );
        assert_eq!(
            km.lookup(&view, &[], Chord::shift(Key::Period)),
            Lookup::Match(Command::SkipForward)
        );
        // `/` cycles what they move, and `?` is still the help in edit mode.
        assert_eq!(
            km.lookup(&edit, &[], Chord::plain(Key::Slash)),
            Lookup::Match(Command::StraightenAxis)
        );
        assert_eq!(
            km.lookup(&edit, &[], Chord::shift(Key::Slash)),
            Lookup::Match(Command::Help)
        );
        assert_eq!(
            km.lookup(&edit, &[], Chord::plain(Key::OpenBracket)),
            Lookup::Match(Command::PrevEdge)
        );
    }

    /// With the grade panel up `\` is the compare, not the level, and Space
    /// is what it is everywhere else: play, or how the picture is shown.
    #[test]
    fn the_grade_panel_compares_on_backslash_and_leaves_space_alone() {
        let km = Keymap::default_bindings();
        let grade = [
            Context::Grade,
            Context::Edit,
            Context::View,
            Context::Global,
        ];
        assert_eq!(
            km.lookup(&grade, &[], Chord::plain(Key::Backslash)),
            Lookup::Match(Command::GradeCompare)
        );
        assert_eq!(
            km.lookup(&grade, &[], Chord::plain(Key::Space)),
            Lookup::Match(Command::CycleDisplay)
        );
        assert_eq!(
            km.binding_label(Command::GradeCompare).as_deref(),
            Some("\\")
        );
    }

    /// `Space` is the one key with two readings and `k` is the one with none:
    /// the router decides what Space means from what is on screen, which is
    /// only safe because the play key that is *only* the play key still exists.
    #[test]
    fn space_asks_the_router_and_k_does_not() {
        let km = Keymap::default_bindings();
        let view = [Context::View, Context::Global];
        assert_eq!(
            km.lookup(&view, &[], Chord::plain(Key::Space)),
            Lookup::Match(Command::CycleDisplay)
        );
        assert_eq!(
            km.lookup(&view, &[], Chord::plain(Key::K)),
            Lookup::Match(Command::PlayPause)
        );
    }

    /// **`s` is a prefix.** Every chord in the family is reachable in both
    /// contexts, the shifted second letter is the same save with its settings
    /// showing, and `s` alone is no longer a save.
    #[test]
    fn the_save_chords_are_reachable_and_s_alone_is_only_a_prefix() {
        let km = Keymap::default_bindings();
        let s = Chord::plain(Key::S);
        for ctxs in [
            vec![Context::View, Context::Global],
            vec![Context::Edit, Context::View, Context::Global],
        ] {
            assert_eq!(km.lookup(&ctxs, &[], s), Lookup::Prefix, "{ctxs:?}");
            for (key, cmd) in SAVE_CHORDS {
                assert_eq!(
                    km.lookup(&ctxs, &[s], Chord::plain(*key)),
                    Lookup::Match(*cmd),
                    "s {key:?} in {ctxs:?}"
                );
            }
            for (key, cmd) in SAVE_CHORDS_SHIFTED {
                assert_eq!(
                    km.lookup(&ctxs, &[s], Chord::shift(*key)),
                    Lookup::Match(*cmd),
                    "s shift+{key:?} in {ctxs:?}"
                );
            }
            // A second letter nobody bound ends the sequence rather than
            // arming it — which is what makes a mistyped chord harmless.
            assert_eq!(km.lookup(&ctxs, &[s], Chord::plain(Key::Q)), Lookup::None);
        }
        // `s j` exists *because* a continuation is not a transport press: the
        // shuttle key is still the shuttle key on its own.
        assert_eq!(
            km.lookup(&[Context::Global], &[], Chord::plain(Key::J)),
            Lookup::Match(Command::ShuttleReverse)
        );
        // The modifier saves are exactly as they were.
        assert_eq!(km.binding_label(Command::SaveAs).as_deref(), Some("S"));
        assert_eq!(
            km.binding_label(Command::SaveFrame).as_deref(),
            Some("Alt+s")
        );
        assert_eq!(km.binding_label(Command::ExportPng).as_deref(), Some("s p"));
    }

    /// The shifted keys the destructive/fresh variants live on, and the one
    /// key whose meaning changes with the mode.
    #[test]
    fn the_shifted_file_keys_and_the_zero_key_mean_what_they_should() {
        let km = Keymap::default_bindings();
        let view = [Context::View, Context::Global];
        let edit = [Context::Edit, Context::View, Context::Global];
        assert_eq!(
            km.lookup(&view, &[], Chord::plain(Key::D)),
            Lookup::Match(Command::Trash)
        );
        assert_eq!(
            km.lookup(&view, &[], Chord::shift(Key::D)),
            Lookup::Match(Command::Delete)
        );
        assert_eq!(
            km.lookup(&view, &[], Chord::shift(Key::R)),
            Lookup::Match(Command::RenameFresh)
        );
        // Delete is the same pair on the key everything else on the machine
        // uses for it — and in edit mode it still belongs to the annotation.
        assert_eq!(
            km.lookup(&view, &[], Chord::plain(Key::Delete)),
            Lookup::Match(Command::Trash)
        );
        let ctrl_delete = Chord {
            mods: Mods {
                ctrl: true,
                shift: false,
                alt: false,
            },
            key: Key::Delete,
        };
        assert_eq!(
            km.lookup(&view, &[], ctrl_delete),
            Lookup::Match(Command::Delete)
        );
        assert_eq!(
            km.lookup(&edit, &[], Chord::plain(Key::Delete)),
            Lookup::Match(Command::DeleteAnnot)
        );
        // …and so do the letters: no key in edit mode may take the *file*.
        for chord in [Chord::plain(Key::D), Chord::shift(Key::D)] {
            assert_eq!(
                km.lookup(&edit, &[], chord),
                Lookup::Match(Command::DeleteAnnot),
                "{chord:?}"
            );
        }
        // …and the help sheet still teaches the letters, which are shorter —
        // as a pair, `d` and `D`, which is the whole of what the two commands
        // are to each other. `Ctrl`+`Delete` is the alias, not the lesson.
        assert_eq!(km.binding_label(Command::Trash).as_deref(), Some("d"));
        assert_eq!(km.binding_label(Command::Delete).as_deref(), Some("D"));
        // `0` is one command in both modes — "put back whatever is on screen"
        // — and the router decides whether that is the edits or the view.
        for ctxs in [view.as_slice(), edit.as_slice()] {
            assert_eq!(
                km.lookup(ctxs, &[], Chord::plain(Key::Num0)),
                Lookup::Match(Command::ResetEdits),
                "{ctxs:?}"
            );
        }
        // …and the zoom reset that is *only* the zoom has a key of its own, in
        // both modes, so it can never be the one that throws work away.
        for ctxs in [view.as_slice(), edit.as_slice()] {
            assert_eq!(
                km.lookup(ctxs, &[], Chord::plain(Key::Z)),
                Lookup::Match(Command::ZoomFit),
                "{ctxs:?}"
            );
        }
        assert_eq!(km.binding_label(Command::ZoomFit).as_deref(), Some("z"));
    }

    /// The number row is a scale in view mode and a palette in edit mode, all
    /// four digits of it.
    #[test]
    fn the_zoom_row_is_four_deep_in_view_and_colors_in_edit() {
        let km = Keymap::default_bindings();
        let view = [Context::View, Context::Global];
        let edit = [Context::Edit, Context::View, Context::Global];
        for (key, cmd) in [
            (Key::Num1, Command::ZoomActual),
            (Key::Num2, Command::ZoomDouble),
            (Key::Num3, Command::ZoomTriple),
            (Key::Num4, Command::ZoomQuadruple),
        ] {
            assert_eq!(km.lookup(&view, &[], Chord::plain(key)), Lookup::Match(cmd));
        }
        for (key, cmd) in [
            (Key::Num1, Command::Color1),
            (Key::Num2, Command::Color2),
            (Key::Num3, Command::Color3),
            (Key::Num4, Command::Color4),
        ] {
            assert_eq!(km.lookup(&edit, &[], Chord::plain(key)), Lookup::Match(cmd));
        }
    }

    /// §6 M15: `r` turns the picture in edit mode and renames the file in view
    /// mode — the same shadowing `d` does, and for the same reason. The flips
    /// are shifted because the plain letters are tools.
    #[test]
    fn rotate_and_flip_shadow_the_rename_only_in_edit_mode() {
        let km = Keymap::default_bindings();
        let view = [Context::View, Context::Global];
        let edit = [Context::Edit, Context::View, Context::Global];
        assert_eq!(
            km.lookup(&edit, &[], Chord::plain(Key::R)),
            Lookup::Match(Command::RotateCw)
        );
        assert_eq!(
            km.lookup(&edit, &[], Chord::shift(Key::R)),
            Lookup::Match(Command::RotateCcw)
        );
        assert_eq!(
            km.lookup(&view, &[], Chord::plain(Key::R)),
            Lookup::Match(Command::Rename)
        );
        assert_eq!(
            km.lookup(&view, &[], Chord::shift(Key::R)),
            Lookup::Match(Command::RenameFresh)
        );
        // The flips take the shifted letters, and the tools keep the plain ones.
        assert_eq!(
            km.lookup(&edit, &[], Chord::shift(Key::H)),
            Lookup::Match(Command::FlipHorizontal)
        );
        assert_eq!(
            km.lookup(&edit, &[], Chord::shift(Key::V)),
            Lookup::Match(Command::FlipVertical)
        );
        assert_eq!(
            km.lookup(&edit, &[], Chord::plain(Key::H)),
            Lookup::Match(Command::ToolHighlight)
        );
        assert_eq!(
            km.lookup(&edit, &[], Chord::plain(Key::V)),
            Lookup::Match(Command::ToolPan)
        );
        // …and none of the four means anything in view mode.
        for chord in [Chord::shift(Key::H), Chord::shift(Key::V)] {
            assert_eq!(km.lookup(&view, &[], chord), Lookup::None, "{chord:?}");
        }
    }

    /// Every command the help would advertise has to be reachable.
    #[test]
    fn every_live_command_has_a_binding() {
        let km = Keymap::default_bindings();
        for &cmd in Command::ALL {
            // M3/M4 commands are registered under contexts that are not live
            // yet, but they are still bound — nothing may be unreachable.
            assert!(
                km.binding_label(cmd).is_some(),
                "{} ({}) has no binding",
                cmd.name(),
                cmd.category().label()
            );
        }
    }

    /// The cut pair, the undo aliases, and the keys that retired: `;`/`'`
    /// start and end a cut in edit mode, Ctrl+z/Ctrl+Shift+z/Ctrl+y mean what
    /// they mean everywhere else on the machine, and `o`/`G`/`X` mean nothing.
    #[test]
    fn cut_keys_undo_aliases_and_retired_letters() {
        let km = Keymap::default_bindings();
        let view = [Context::View, Context::Global];
        let edit = [Context::Edit, Context::View, Context::Global];
        assert_eq!(
            km.lookup(&edit, &[], Chord::plain(Key::Semicolon)),
            Lookup::Match(Command::CutStart)
        );
        assert_eq!(
            km.lookup(&edit, &[], Chord::plain(Key::Quote)),
            Lookup::Match(Command::CutEnd)
        );
        let ctrl = |shift, key| Chord {
            mods: Mods {
                ctrl: true,
                shift,
                alt: false,
            },
            key,
        };
        for ctxs in [view.as_slice(), edit.as_slice()] {
            assert_eq!(
                km.lookup(ctxs, &[], ctrl(false, Key::Z)),
                Lookup::Match(Command::Undo)
            );
            assert_eq!(
                km.lookup(ctxs, &[], ctrl(true, Key::Z)),
                Lookup::Match(Command::Redo)
            );
            assert_eq!(
                km.lookup(ctxs, &[], ctrl(false, Key::Y)),
                Lookup::Match(Command::Redo)
            );
            assert_eq!(
                km.lookup(ctxs, &[], ctrl(false, Key::R)),
                Lookup::Match(Command::Redo)
            );
            // The unmodified pair, in both contexts: `u` out, `U` back.
            assert_eq!(
                km.lookup(ctxs, &[], Chord::plain(Key::U)),
                Lookup::Match(Command::Undo)
            );
            assert_eq!(
                km.lookup(ctxs, &[], Chord::shift(Key::U)),
                Lookup::Match(Command::Redo)
            );
        }
        // …and the help sheet teaches `U`, the one that sits next to the undo,
        // rather than any of the control-key aliases: a capital is cheaper
        // than a `Ctrl` (`binding_label`).
        assert_eq!(km.binding_label(Command::Redo).as_deref(), Some("U"));
        // `o` is two things, one per mode, and neither of them is the old
        // OpenWith: open *a file* in view mode, the out point of a trim in
        // edit mode. Edit is the more specific context, so it wins there.
        assert_eq!(
            km.lookup(&view, &[], Chord::plain(Key::O)),
            Lookup::Match(Command::OpenFile)
        );
        assert_eq!(
            km.lookup(&edit, &[], Chord::plain(Key::O)),
            Lookup::Match(Command::SetOut)
        );
        // The retired letters: `G` is not a second way to the last file, `X`
        // is not a cut — it is the crop's aspect lock now.
        assert_eq!(km.lookup(&view, &[], Chord::shift(Key::G)), Lookup::None);
        assert_eq!(
            km.lookup(&edit, &[], Chord::shift(Key::X)),
            Lookup::Match(Command::CropLock)
        );
        assert_eq!(km.lookup(&view, &[], Chord::shift(Key::X)), Lookup::None);
    }

    /// The grade panel's keys: `w` is the pipette in edit mode and still the
    /// section plane in view mode, `C` the clipping warnings, and the look is
    /// copied and pasted with `Ctrl`+`Shift`+`c`/`v` from either mode.
    #[test]
    fn the_grade_panels_keys() {
        let mut km = Keymap::default_bindings();
        let view = [Context::View, Context::Global];
        let edit = [Context::Edit, Context::View, Context::Global];
        assert_eq!(
            km.lookup(&edit, &[], Chord::plain(Key::W)),
            Lookup::Match(Command::PickWhite)
        );
        assert_eq!(
            km.lookup(&view, &[], Chord::plain(Key::W)),
            Lookup::Match(Command::SectionPlane)
        );
        assert_eq!(
            km.lookup(&edit, &[], Chord::shift(Key::C)),
            Lookup::Match(Command::ToggleClipping)
        );
        assert!(
            km.register(
                Context::Edit,
                vec![Chord::plain(Key::J)],
                Command::ToggleClipping
            )
            .is_err(),
            "`j` is the shuttle's, in every context"
        );
        let chord = |key| Chord {
            mods: Mods {
                ctrl: true,
                shift: true,
                alt: false,
            },
            key,
        };
        for contexts in [&view[..], &edit[..]] {
            assert_eq!(
                km.lookup(contexts, &[], chord(Key::C)),
                Lookup::Match(Command::CopyLook)
            );
            assert_eq!(
                km.lookup(contexts, &[], chord(Key::V)),
                Lookup::Match(Command::PasteLook)
            );
        }
        // The plain pair keeps its meanings.
        assert_eq!(
            km.lookup(&edit, &[], Chord::plain(Key::C)),
            Lookup::Match(Command::ToolCrop)
        );
        assert_eq!(
            km.binding_label(Command::CopyLook).as_deref(),
            Some("Ctrl+C")
        );
    }
}
