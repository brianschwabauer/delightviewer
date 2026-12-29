//! The command table (§5, §6 M1): every user-invocable action, with the
//! metadata the keymap help and `keymap.toml` overrides are generated from, so
//! the two can never drift.
//!
//! Copied in shape from `delightvideo/crates/dv-app/src/command.rs` — one
//! macro, one list, `name()`/`title()`/`category()`/`from_name()` derived from
//! it. Every M1 action goes through this enum; nothing acts on a raw key.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Category {
    Transport,
    Navigation,
    View,
    Edit,
    File,
    App,
}

impl Category {
    pub fn label(self) -> &'static str {
        match self {
            Category::Transport => "Transport",
            Category::Navigation => "Navigation",
            Category::View => "View",
            Category::Edit => "Edit",
            Category::File => "File",
            Category::App => "App",
        }
    }
}

macro_rules! commands {
    ( $( $variant:ident, $name:literal, $title:literal, $cat:ident; )+ ) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum Command {
            $( $variant, )+
        }

        impl Command {
            pub const ALL: &'static [Command] = &[ $( Command::$variant, )+ ];

            /// Stable kebab-case identifier — the name used in `keymap.toml`
            /// and in the `DLV_DEBUG_CMDS` script (§8).
            pub fn name(self) -> &'static str {
                match self { $( Command::$variant => $name, )+ }
            }

            /// Human title, shown in the keymap help.
            pub fn title(self) -> &'static str {
                match self { $( Command::$variant => $title, )+ }
            }

            pub fn category(self) -> Category {
                match self { $( Command::$variant => Category::$cat, )+ }
            }

            pub fn from_name(name: &str) -> Option<Command> {
                match name {
                    $( $name => Some(Command::$variant), )+
                    _ => None,
                }
            }
        }
    };
}

commands! {
    // Transport — the hard-reserved keys (§5). M1 registers them so `j k l [ ]`
    // are genuinely spoken for; M2 gives them behavior.
    PlayPause,        "play-pause",       "Play / pause",              Transport;
    ShuttleReverse,   "shuttle-reverse",  "Shuttle reverse",           Transport;
    ShuttleForward,   "shuttle-forward",  "Shuttle forward",           Transport;
    SkipBack,         "skip-back",        "Skip back 10 s, or 10 layers",  Transport;
    SkipForward,      "skip-forward",     "Skip forward 10 s, or 10 layers", Transport;
    // Session state, like the mute beside it: it belongs to the sitting rather
    // than to the file, so nothing is written and nothing is remembered.
    ToggleLoop,       "toggle-loop",      "Loop what is playing",      Transport;
    PrevEdge,         "prev-edge",        "Previous edge",             Transport;
    NextEdge,         "next-edge",        "Next edge",                 Transport;
    StepBack,         "step-back",        "Step back a frame, or a command", Transport;
    StepForward,      "step-forward",     "Step forward a frame, or a command", Transport;
    Mute,             "mute",             "Mute",                      Transport;
    VolumeUp,         "volume-up",        "Volume up",                 Transport;
    VolumeDown,       "volume-down",      "Volume down",               Transport;

    // Navigation between files in the directory (§6 M1).
    PrevSibling,      "prev-sibling",     "Previous file",             Navigation;
    NextSibling,      "next-sibling",     "Next file",                 Navigation;
    FirstSibling,     "first-sibling",    "First file in folder",      Navigation;
    LastSibling,      "last-sibling",     "Last file in folder",       Navigation;
    PageUp,           "page-up",          "Previous page",             Navigation;
    PageDown,         "page-down",        "Next page",                 Navigation;
    // A *folder* page: ten files at a time, which is what PgUp/PgDn mean
    // everywhere there is a list and no document to page through.
    JumpBack,         "jump-back",        "Back 10 files, or one layer", Navigation;
    JumpForward,      "jump-forward",     "Forward 10 files, or one layer", Navigation;
    PageFirst,        "page-first",       "First page",                Navigation;
    PageLast,         "page-last",        "Last page",                 Navigation;
    Find,             "find",             "Find in the document",      Navigation;

    // View transform (§4.3).
    ZoomIn,           "zoom-in",          "Zoom in",                   View;
    ZoomOut,          "zoom-out",         "Zoom out",                  View;
    ZoomFit,          "zoom-fit",         "Fit to window",             View;
    ZoomActual,       "zoom-actual",      "Zoom to 100%",              View;
    ZoomDouble,       "zoom-double",      "Zoom to 200%",              View;
    // The rest of the row does what the first two do. `1` `2` alone left `3`
    // and `4` looking unbound rather than reserved, and a pixel-peeping pass
    // over a screenshot is exactly where 300% and 400% are the numbers you
    // want without counting `=` presses.
    ZoomTriple,       "zoom-triple",      "Zoom to 300%",              View;
    ZoomQuadruple,    "zoom-quadruple",   "Zoom to 400%",              View;
    ToggleInfo,       "toggle-info",      "Info panel",                View;
    // `I` — the same fact at the other length. The bar is one line you glance
    // at; this is the table behind it, EXIF and all, for when the glance was
    // the wrong question.
    ToggleDetails,    "toggle-details",   "All the file's details",    View;
    // **Space, and the one rule that decides what it means**: it plays what
    // plays, and changes how everything else is *shown* — the background
    // behind a transparent picture, the wireframe on a model. One command
    // rather than three, for `Escape`'s reason: which of them it is, is a
    // question about what is on screen, and the router is where that is known.
    CycleDisplay,     "cycle-display",    "Play, or change how it is shown", View;
    // §6 M14. One key for the whole control: it turns the plane on, then walks
    // it round the three axes, then puts it away — because "is it cut" and
    // "which way" are the same question asked one press apart.
    SectionPlane,     "section-plane",    "Section plane: x / y / z / off", View;
    // `W` (2026-08-08). The plane and its position hold still and the half you
    // are looking at swaps — one key, not a second axis ladder.
    FlipSection,      "flip-section",     "Flip the cut to the other side", View;
    Fullscreen,       "fullscreen",       "Fullscreen",                View;
    ToggleEdit,       "toggle-edit",      "Edit mode",                 View;

    // Edit mode (§5, §6 M4). Everything here is bound in `Context::Edit`,
    // which `App::contexts` only pushes while edit mode is on — so `a`, `b`,
    // `c`… mean nothing at all in view mode and the View bindings they shadow
    // (`1`/`2` zoom, `=`/`-` zoom, `←`/`→` navigate) come back the moment Tab
    // is pressed again.
    ToolPan,          "tool-pan",         "Select / pan tool",         Edit;
    ToolArrow,        "tool-arrow",       "Arrow tool",                Edit;
    ToolBox,          "tool-box",         "Box tool",                  Edit;
    ToolEllipse,      "tool-ellipse",     "Ellipse tool",              Edit;
    ToolHighlight,    "tool-highlight",   "Highlighter",               Edit;
    ToolPen,          "tool-pen",         "Pen tool",                  Edit;
    ToolText,         "tool-text",        "Text tool",                 Edit;
    ToolPixelate,     "tool-pixelate",    "Pixelate tool",             Edit;
    ToolSignature,    "tool-signature",   "Signature tool",            Edit;
    AdoptSignature,   "adopt-signature",  "Adopt a new signature…",    Edit;
    ToolCrop,         "tool-crop",        "Crop tool",                 Edit;
    GradePanel,       "grade-panel",      "Grade panel",               Edit;
    GradePrev,        "grade-prev",       "Previous grade slider, or page", Edit;
    GradeNext,        "grade-next",       "Next grade slider, or page",     Edit;
    GradeLess,        "grade-less",       "Decrease grade slider",     Edit;
    GradeMore,        "grade-more",       "Increase grade slider",     Edit;
    // The grade panel's three switches with keys. The clipping warnings and
    // the pipette are ways of looking and of reaching, not edits; the look is
    // a grade and a finish lifted off one picture and put on the next.
    ToggleClipping,   "toggle-clipping",  "Clipping warnings",         Edit;
    PickWhite,        "pick-white",       "White balance from a point", Edit;
    CopyLook,         "copy-look",        "Copy the look",             Edit;
    PasteLook,        "paste-look",       "Paste the look",            Edit;
    // The grade panel's own keys, bound in `Context::Grade` and so only
    // while it is open. Compare is held or tapped: held, the look comes off
    // for as long as the key is down; tapped, until it is tapped again (or
    // Esc, or the look changes). `0` twice is the whole look, Backspace only
    // ever the row.
    GradeCompare,     "grade-compare",    "Hold, or tap, to see the picture without the look", Edit;
    GradeSectionPrev, "grade-section-prev", "Previous section of the grade panel", Edit;
    GradeSectionNext, "grade-section-next", "Next section of the grade panel", Edit;
    GradeFirst,       "grade-first",      "First row of the grade panel", Edit;
    GradeLast,        "grade-last",       "Last row of the grade panel", Edit;
    GradeType,        "grade-type",       "Type a value into the focused row", Edit;
    GradeReset,       "grade-reset",      "Reset the focused row (twice: the whole look)", Edit;
    GradeResetRow,    "grade-reset-row",  "Reset the focused row",     Edit;
    // §6 M15. Non-destructive, like everything else here: the edit carries an
    // orientation and the pixels are never turned until a save turns them.
    // Repeated presses accumulate, because the group they compose in says they
    // do — `r r` is a half turn and `r r r r` is nothing at all.
    RotateCw,         "rotate-cw",        "Rotate 90° clockwise",      Edit;
    RotateCcw,        "rotate-ccw",       "Rotate 90° counterclockwise",  Edit;
    FlipHorizontal,   "flip-horizontal",  "Flip left to right",        Edit;
    FlipVertical,     "flip-vertical",    "Flip top to bottom",        Edit;
    // The straighten and the keystones, in the crop tool: a level drawn
    // along something that should be level (two for the guided upright), the
    // selected one of the three a step at a time — a tenth of a degree or
    // one keystone step, Shift ten of them — and the selector itself.
    Level,            "level",            "Straighten: level along a line (two: upright)", Edit;
    StraightenLess,   "straighten-less",  "Straighten or keystone: less (Shift ×10)", Edit;
    StraightenMore,   "straighten-more",  "Straighten or keystone: more (Shift ×10)", Edit;
    StraightenAxis,   "straighten-axis",  "Straighten: rotate, vertical or horizontal keystone", Edit;
    CropTop,          "crop-top",         "Crop: top edge (Alt grows)",    Edit;
    CropBottom,       "crop-bottom",      "Crop: bottom edge (Alt grows)", Edit;
    CropLeft,         "crop-left",        "Crop: left edge (Alt grows)",   Edit;
    CropRight,        "crop-right",       "Crop: right edge (Alt grows)",  Edit;
    // The aspect lock, while the crop tool is in hand. The ratio itself is
    // the band's menu, or typed: a digit opens the band's field with it.
    CropLock,         "crop-lock",        "Crop: lock the aspect ratio (1–9 types one)", Edit;
    Redo,             "redo",             "Redo",                      Edit;
    ResetEdits,       "reset-edits",      "Reset all edits (crop tool: crop; twice, straighten)", Edit;
    WidthUp,          "width-up",         "Thicker stroke",            Edit;
    WidthDown,        "width-down",       "Thinner stroke",            Edit;
    Confirm,          "confirm",          "Apply / commit",            Edit;
    DeleteAnnot,      "delete-annot",     "Delete the selected annotations", Edit;
    Color1,           "color-1",          "Color 1 (red)",            Edit;
    Color2,           "color-2",          "Color 2 (orange)",         Edit;
    Color3,           "color-3",          "Color 3 (yellow)",         Edit;
    Color4,           "color-4",          "Color 4 (green)",          Edit;
    Color5,           "color-5",          "Color 5 (blue)",           Edit;
    Color6,           "color-6",          "Color 6 (purple)",         Edit;
    Color7,           "color-7",          "Color 7 (black)",          Edit;
    Color8,           "color-8",          "Color 8 (white)",          Edit;
    Color9,           "color-9",          "Color 9 (accent)",         Edit;
    SetIn,            "set-in",           "Set in point",              Edit;
    SetOut,           "set-out",          "Set out point",             Edit;
    // A cut is a range, and the range has two ends: `;` marks where it starts
    // and `'` commits where it ends — the same grammar `i`/`o` already teach
    // for the kept range, applied to the removed one. The keys sit right of
    // `l`, where delightvideo keeps its own playhead surgery.
    CutStart,         "cut-start",        "Start a cut at the playhead", Edit;
    CutEnd,           "cut-end",          "End the cut at the playhead", Edit;
    Save,             "save",             "Save a new version",        Edit;
    SaveFrame,        "save-frame",       "Save this frame as a still", Edit;
    SaveOverwrite,    "save-overwrite",   "Overwrite in place",        Edit;
    // `S` and `Alt`+`S`: the same two saves as `s` and `Alt`+`s`, with the
    // settings showing. The keyframe stream copy used to be `C`; it is a
    // *format* in this dialog now, because that is what it always was.
    SaveAs,           "save-as",          "Save as…",                  Edit;
    SaveFrameAs,      "save-frame-as",    "Save this frame as…",       Edit;
    // **The `s` chords** — one export each, at the format's own defaults, and
    // the shifted second letter opens the settings for the same export (the
    // lowercase-is-easy grammar, one level in). A format the file on screen
    // cannot produce is not offered and does nothing: `Command::name` is the
    // format, and `SaveAs::select` is the one place that knows whether this
    // document can be written that way.
    ExportPng,        "export-png",       "Export a PNG",              Edit;
    ExportJpeg,       "export-jpeg",      "Export a JPEG",             Edit;
    ExportAvif,       "export-avif",      "Export an AVIF",            Edit;
    ExportGif,        "export-gif",       "Export a GIF",              Edit;
    ExportMp4,        "export-mp4",       "Export an MP4",             Edit;
    // One chord, two formats: the web's picture format and the web's video
    // format are the same answer to "put this on a page", and which of the two
    // is meant is a question about the file rather than about the key.
    ExportWeb,        "export-web",       "Export WebP, or WebM",      Edit;
    ExportPdf,        "export-pdf",       "Export a PDF",              Edit;
    ExportSvg,        "export-svg",       "Export an SVG",             Edit;
    ExportClipboard,  "export-clipboard", "Export to the clipboard",   Edit;
    ExportRepeat,     "export-repeat",    "Repeat the last export",    Edit;
    ExportReveal,     "export-reveal",    "Save, and show it in the file manager", Edit;

    // File operations (§5, §6 M1).
    OpenFile,         "open-file",        "Open a file…",              File;
    // Paper, through CUPS (`cups.rs`). A card of its own rather than a save
    // format: the questions — which printer, how many, which pages, what
    // paper — are about the printer, and none of them is a question `s` asks.
    Print,            "print",            "Print…",                    File;
    CopyImage,        "copy-image",       "Copy image to clipboard",   File;
    // Enter, and only in a stdin screenshot session (§the screenshot pipe):
    // the satty muscle memory — accept what is on screen, edits baked in, put
    // it on the clipboard and get out of the way. Anywhere else it is inert,
    // because a viewer that quits on Enter is a viewer that eats a stray key.
    CopyQuit,         "copy-quit",        "Copy the result and quit (screenshot)", File;
    CopyPath,         "copy-path",        "Copy file path",            File;
    CopyText,         "copy-text",        "Copy the selected text",    File;
    SelectAll,        "select-all",       "Select all text on the page", File;
    Trash,            "trash",            "Move to trash",             File;
    Delete,           "delete",           "Delete permanently",        File;
    Rename,           "rename",           "Rename",                    File;
    RenameFresh,      "rename-fresh",     "Rename from scratch",       File;
    Undo,             "undo",             "Undo",                      File;

    // App.
    Quit,             "quit",             "Quit",                      App;
    Escape,           "escape",           "Cancel / back",             App;
    Help,             "help",             "Keymap help",               App;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_round_trips_through_its_name() {
        for &cmd in Command::ALL {
            assert_eq!(Command::from_name(cmd.name()), Some(cmd), "{cmd:?}");
        }
    }

    #[test]
    fn names_are_unique_and_kebab_case() {
        let mut seen: Vec<&str> = Command::ALL.iter().map(|c| c.name()).collect();
        let count = seen.len();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), count, "duplicate command name");
        for name in seen {
            // Digits are allowed — `color-1` is a name, not a typo — but
            // nothing else beyond lowercase and hyphens.
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "{name} is not kebab-case"
            );
        }
    }
}
