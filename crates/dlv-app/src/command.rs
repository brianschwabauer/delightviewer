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
    File,
    App,
}

impl Category {
    pub fn label(self) -> &'static str {
        match self {
            Category::Transport => "Transport",
            Category::Navigation => "Navigation",
            Category::View => "View",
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
    // are genuinely spoken for; M2 gives them behaviour.
    PlayPause,        "play-pause",       "Play / pause",              Transport;
    ShuttleReverse,   "shuttle-reverse",  "Shuttle reverse",           Transport;
    ShuttleForward,   "shuttle-forward",  "Shuttle forward",           Transport;
    SkipBack,         "skip-back",        "Skip back 10 s",            Transport;
    SkipForward,      "skip-forward",     "Skip forward 10 s",         Transport;
    PrevEdge,         "prev-edge",        "Previous edge",             Transport;
    NextEdge,         "next-edge",        "Next edge",                 Transport;
    StepBack,         "step-back",        "Step back one frame",       Transport;
    StepForward,      "step-forward",     "Step forward one frame",    Transport;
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
    PageFirst,        "page-first",       "First page",                Navigation;
    PageLast,         "page-last",        "Last page",                 Navigation;

    // View transform (§4.3).
    ZoomIn,           "zoom-in",          "Zoom in",                   View;
    ZoomOut,          "zoom-out",         "Zoom out",                  View;
    ZoomFit,          "zoom-fit",         "Fit to window",             View;
    ZoomActual,       "zoom-actual",      "Zoom to 100%",              View;
    ZoomDouble,       "zoom-double",      "Zoom to 200%",              View;
    ToggleInfo,       "toggle-info",      "Info panel",                View;
    Fullscreen,       "fullscreen",       "Fullscreen",                View;
    ToggleEdit,       "toggle-edit",      "Edit mode",                 View;

    // File operations (§5, §6 M1).
    CopyImage,        "copy-image",       "Copy image to clipboard",   File;
    CopyPath,         "copy-path",        "Copy file path",            File;
    Trash,            "trash",            "Move to trash",             File;
    Rename,           "rename",           "Rename",                    File;
    OpenWith,         "open-with",        "Open with default app",     File;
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
            assert!(
                name.chars().all(|c| c.is_ascii_lowercase() || c == '-'),
                "{name} is not kebab-case"
            );
        }
    }
}
