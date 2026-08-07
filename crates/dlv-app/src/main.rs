//! delightviewer — a native quick-look-style media viewer for Wayland.
//!
//! M0 is the shell plus stills, view-only (§6): open a file, letterbox it,
//! `q`/`Esc` to quit. The cold-start ordering it establishes (§4.1) is the
//! part every later milestone builds on — workers before window, placeholder
//! before pixels, real frame swapped in when it lands.

mod app;
mod command;
mod edit;
mod export;
mod fileops;
mod gesture;
mod graphics;
mod keymap;
mod playback;
mod rerender;
mod state;
mod ui;
mod video;
mod videoexport;

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Instant;

use winit::event_loop::EventLoop;

/// The only thing anyone sends the event loop: "a worker has something".
///
/// M1 bounded `about_to_wait` to 2 ms whenever a decode was in flight, because
/// worker results arrive on an mpsc channel rather than as winit events. With
/// playback in the picture that poll is no longer acceptable, so the workers
/// ring this bell instead and the loop goes back to a plain `Wait` (§6 M2).
#[derive(Debug, Clone, Copy)]
pub struct Wake;

/// Process start, captured as the very first thing `main` does — every §4.1
/// timing in the log is relative to it.
static START: OnceLock<Instant> = OnceLock::new();

/// Milliseconds since process start, for the cold-start log.
pub fn since_start_ms() -> f32 {
    START
        .get()
        .map(|t| t.elapsed().as_secs_f32() * 1000.0)
        .unwrap_or(0.0)
}

const HELP: &str = "\
delightviewer — view any media file

usage:
  delightviewer <file>
  delightviewer --help | --version

keys:
  ?             show the full keymap
  q, Esc        quit
  ←/→, Home/End previous / next file, first / last
  PgUp/PgDn     back / forward 10 files
  ↑/↓           volume — in edit mode, the clip's own gain
  =/-, z, 1, 2  zoom, fit to window, 100%, 200%
                (0 also fits — until something is edited, when it resets)
  k, Space      play / pause · j / l shuttle · , / . frame step
  [ / ]         jump to the previous / next mark (in, out, cut edges)
  i             info bar — name, format, size and dates along the top
  y / Y         copy image / copy path
  d / u         trash / undo · D delete permanently
  r / R         rename · rename from scratch (keeps the extension)
  Tab, a b e …  edit mode — Tab toggles it, and any tool key enters it:
                v pan · a arrow · c crop · x pixelate · g grade
                b e h p t box/ellipse/highlight/pen/text — one toolbar
                slot, wearing the last one used (hold it for the list)
                1-9 colour · +/- stroke size · 0 reset all edits
                u / Ctrl+r undo / redo
                video: i/o trim in/out · X cut range
                s save -vN · S save as… (format, quality, name, audio,
                keyframe copy) · Alt+s save this frame · Alt+S save
                frame as… · Ctrl+s overwrite in place
";

fn main() {
    let _ = START.set(Instant::now());
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    // Argv by hand (§4.1): a clap parse is measurable next to a 250 ms budget,
    // and there is exactly one argument.
    let path = match parse_args() {
        Ok(Some(p)) => p,
        Ok(None) => return,
        Err(code) => std::process::exit(code),
    };

    // Workers first, window second — the decode is already running while wgpu
    // negotiates an adapter (§4.1).
    let library = state::Library::start(&path);

    let event_loop = match EventLoop::<Wake>::with_user_event().build() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("error: could not start the event loop: {e}");
            std::process::exit(1);
        }
    };
    let proxy = event_loop.create_proxy();
    library.set_waker(std::sync::Arc::new(move || {
        let _ = proxy.send_event(Wake);
    }));
    let mut app = app::App::new(path, library);
    if let Err(e) = event_loop.run_app(&mut app) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

/// `Ok(Some(path))` to open, `Ok(None)` when we already printed and are done,
/// `Err(exit_code)` on a usage error.
fn parse_args() -> Result<Option<PathBuf>, i32> {
    let mut file: Option<PathBuf> = None;
    for arg in std::env::args_os().skip(1) {
        match arg.to_str() {
            Some("-h") | Some("--help") => {
                print!("{HELP}");
                return Ok(None);
            }
            Some("-V") | Some("--version") => {
                println!("delightviewer {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            Some(s) if s.starts_with('-') && s.len() > 1 => {
                eprintln!("error: unknown option {s}\n\n{HELP}");
                return Err(2);
            }
            _ if file.is_none() => file = Some(PathBuf::from(arg)),
            _ => {
                eprintln!("error: delightviewer opens one file at a time\n\n{HELP}");
                return Err(2);
            }
        }
    }
    match file {
        // Canonicalized once, here, so that every later comparison — decode
        // results against the displayed file, the sibling list against its
        // members — is comparing the same spelling of the same path.
        Some(p) if p.exists() => Ok(Some(p.canonicalize().unwrap_or(p))),
        Some(p) => {
            eprintln!("error: {} does not exist", p.display());
            Err(1)
        }
        None => {
            eprint!("{HELP}");
            Err(2)
        }
    }
}
