# delightviewer

A native quick-look-style media viewer for Wayland, written in Rust on winit,
egui and wgpu. It opens stills (PNG, JPEG, WebP, GIF, BMP, TIFF, AVIF, HEIC,
QOI, ICO, TGA, PNM, DDS, JPEG XL, EXR and HDR), camera RAW, animated stills
(gif, apng, webp, avif, jxl), video and audio through ffmpeg, PDF and SVG, 3D
models (stl, obj, ply, 3mf), sliced gcode, and fonts as a specimen sheet. Video
includes live RTSP streams (a security camera), which play on open, reconnect
on their own and trade the transport bar for a LIVE badge. Everything it does
to a file is non-destructive. Annotations, crop, pixelate, grade, trim and cut
are an edit layer over the original until you save a new version or export,
and the viewer keeps that layer between sessions. It is built around a cold
start you do not wait for: the decode workers start before the window does, and
yazi's own preview thumbnail stands in for the first frame when there is one.
Navigation and zoom are a port of the delightstack Carousel's gesture system,
so panning, pinching and the swipe-to-dismiss carry the same momentum they do
on the web.

A camera RAW shows the JPEG the camera embedded in it. A Canon CR2 opened in
edit mode is developed from its sensor data instead, so the grade works on the
RAW itself. Other RAW formats, and a CR2 it cannot develop (an sRAW, a body it
does not know), are edited through their preview.

Stills are converted to sRGB when they are decoded: an embedded ICC profile
(matrix/TRC RGB profiles; LUT, CMYK and gray profiles are left alone), Adobe
RGB declared in EXIF, and Display P3 or BT.2020 tags in AVIF, HEIC and JPEG XL.
The details table (`I`) names the source profile in a `Profile` row. PQ and HLG
stills are not handled and show unconverted. HDR video (PQ/HDR10 and HLG,
BT.2020) is tone-mapped to SDR for playback, export and saved frames, with the
BT.2390 curve and a 203-nit reference white. Dolby Vision without an HDR10 or
HLG base layer is not handled.

## Screenshots

![A photo in edit mode with the grade panel open](docs/screenshots/photo-grade.avif)

![A PDF page, with the info bar showing](docs/screenshots/pdf.avif)

![Video playback with the transport bar, chapter notches and trim marks](docs/screenshots/video-transport.avif)

![An STL model on the turntable](docs/screenshots/model.avif)

![Annotations — box, arrow and text — over a night photo in edit mode](docs/screenshots/edit-annotate.avif)

![The `?` overlay listing the full keymap](docs/screenshots/help.avif)

The demo media in these screenshots is CC-licensed — credits in
[docs/screenshots/CREDITS.md](docs/screenshots/CREDITS.md).

## Requirements

- A **Wayland** compositor. Developed on Hyprland; nothing in the viewer is
  Hyprland-specific.
- A GPU wgpu can reach — **Vulkan** on Linux.
- **ffmpeg 9.x** `libav*` libraries, at build and run time:
  `libavcodec` (63), `libavformat`, `libavutil`, `libswscale`, `libswresample`,
  `libavfilter`, `libavdevice`. `ffmpeg-next` 9 (9.1 in `Cargo.lock`) pins the
  pairing.
- **ALSA/PipeWire** for audio out (cpal).

Optional, each degrading to a missing feature rather than a failure:

- `libpdfium.so` for PDF — see below.
- The `ffmpeg` **CLI** for video export, the model turntable export, AVIF
  saves, and animated WebP and AVIF saves.
- `wl-clipboard` (`wl-copy`) for copy-image and copy-path.
- `gio` for `d` (trash) and its undo.
- CUPS's client tools (`lpstat`, `lpoptions`, `lp`) for `Ctrl+p` — the viewer
  prints to whatever printers CUPS already has set up.
- An XDG desktop portal implementing `org.freedesktop.portal.Desktop`
  `FileChooser.OpenFile`, for `o` — the viewer never draws a picker of its own.
- `xdg-open`, to follow a PDF's web and mail links, and for `s o` when no file
  manager answers `org.freedesktop.FileManager1.ShowItems` (it then opens the
  folder instead of pointing at the file).
- A **session bus**, for MPRIS — see below.

## Media keys and playerctl: MPRIS

The first video or audio file of a session puts the viewer on the session bus as
`org.mpris.MediaPlayer2.delightviewer`, so the hardware media keys, `playerctl`
and a Waybar media module drive the transport:

```sh
playerctl -p delightviewer status      # Playing / Paused / Stopped
playerctl -p delightviewer metadata    # the file name, its URL and its length
playerctl -p delightviewer play-pause  # what k and Space do
playerctl -p delightviewer next        # the → key: the next file in the folder
```

Play, pause, stop, next, previous and quit; the name and length of what is
playing. Not seeking — `CanSeek` is false, because a media key has never needed
it. Navigation is the arrow keys it stands for, so `next` works on a folder of
photographs too; while the file on screen is not a clip the player reports
`Stopped` and nothing to play, and the bus name stays put rather than flapping
on every arrow key.

A second viewer takes `…delightviewer.instance<pid>` instead, which is the
spec's own answer and keeps both windows controllable.

Nothing is linked for this: it is the same hand-rolled D-Bus as the file chooser
(`crates/dlv-app/src/dbus.rs`), a few hundred lines the other way round. A
machine with no session bus simply has no MPRIS, like every other integration in
the list above.

## PDF support: `libpdfium.so`

Every PDF job goes through pdfium, **dynamically linked at runtime**. It draws
the pages, reads form fields, links and text, writes your marks and form
answers into a saved copy, and draws the pages that go to the printer. Nothing
is linked at build time, so the viewer builds and everything except PDF runs on
a machine that has no pdfium at all; opening a PDF without one shows

> PDF support needs libpdfium — see README

and nothing else breaks.

With pdfium in place, a form is filled in view mode: click a field and type,
and a save writes the answers into the fields themselves, so other readers find
them. XFA forms are declined. A link shows where it goes when the pointer is on
it; clicking it goes to that page, or hands an `http`, `https` or `mailto`
address to `xdg-open`. Drag across text to select it, double-click a word or
triple-click a line, and `Ctrl+c` copies it; `/` or `Ctrl+f` finds text
anywhere in the document. A password-protected PDF asks for its password, and
can then be viewed and printed but not edited. The signature tool (`n`) places a
signature you drew or typed once, on a PDF or any picture. It is a picture of a
name, not a cryptographic signature.

The library is looked for in this order:

1. `$DLV_PDFIUM_LIB` — an explicit path to the `.so`.
2. `~/.local/lib/delightviewer/libpdfium.so`
3. `target/libpdfium.so` in this checkout (debug builds only).
4. The system library path — which is what the AUR package installs.

Pick **one** of:

**AUR (system-wide).**

```sh
paru -S pdfium-binaries      # installs /usr/lib/libpdfium.so
```

**Prebuilt binary (no root, what this checkout was developed against).** The
`pdfium_7881` feature in `crates/dlv-doc/Cargo.toml` pins the API version, so
take the matching `chromium/7881` release:

```sh
mkdir -p ~/.local/lib/delightviewer
curl -L -o /tmp/pdfium.tgz \
  'https://github.com/bblanchon/pdfium-binaries/releases/download/chromium%2F7881/pdfium-linux-x64.tgz'
tar -xzf /tmp/pdfium.tgz -C /tmp lib/libpdfium.so
mv /tmp/lib/libpdfium.so ~/.local/lib/delightviewer/
```

A newer pdfium works too. Bump the `pdfium_NNNN` feature to match, or leave it
where it is: the viewer then calls only functions that 7881 already has, and
anything added later is invisible to it.

## Building

```sh
cargo build --release
```

The binary is `target/release/delightviewer`.

The build is standalone — no sibling checkouts needed. `crates/dv-core`,
`crates/dv-media` and `crates/dv-playback` are vendored from the delightvideo
project (same author, also GPL-3.0-or-later); `dv-media`'s `transcribe` feature
is off here, since the viewer never transcribes.

Tests are `cargo test --workspace`. `fixtures/` holds the generated files the
viewer's own tests name — images and animated stills from `ffmpeg -f lavfi`, a
three-page PDF, an SVG, a handful of models — and is checked in. The vendored
`dv-*` crates instead generate their media fixtures on demand into
`build/assets/` via `build/test-assets.sh` (needs the `ffmpeg` CLI; those tests
skip cleanly without it). That directory is gitignored — run
`bash build/test-assets.sh` once before `cargo test` if a parallel first run
races on a half-written file. CI pins its Rust toolchain in
`.github/workflows/ci.yml` and runs clippy with `-D warnings` before the tests.

The tests include a corruption harness (`crates/dlv-doc/src/corrupt.rs` and
`crates/dlv-app/src/corrupt.rs`): every parser that reads untrusted bytes is
fed mutated copies of real and synthetic inputs, and a panic, a hang or a
runaway allocation fails the case. `DLV_CORRUPT_ITERS` sets the number of cases per parser. A
failure prints its case seed, and `DLV_CORRUPT_REPLAY=0x…` runs that case
alone. pdfium and ffmpeg are never fed mutated files.

`crates/dlv-app/src/app/snapshot.rs` draws the real UI on a headless GPU device
from a script of keys, commands and pointer steps, and writes each frame as a
PNG, with no window. It is an ignored test: set `DLV_SNAPSHOT_FILE`,
`DLV_SNAPSHOT_SCRIPT` and `DLV_SNAPSHOT_DIR`, then run
`cargo test -p dlv-app snapshot -- --ignored --nocapture`. Its header lists the
script steps and the `XDG_*` folders that keep a run off your real data.

Code comments cite `§N.N` sections — those point into an internal design
document, kept because the author navigates by them.

## Installing

Either path installs the same four things: the binary, a `.desktop` entry, the
icon, and a small shared-mime-info file. Both are optional — the binary runs
fine straight out of `target/release`; the rest is what makes the viewer a real
choice in "Open With".

**Arch, with makepkg.** The `PKGBUILD` at the repo root builds *this* checkout
rather than cloning anything, so there is no source tarball and no second copy
of the tree:

```sh
makepkg -si
```

It is a `-git` package (`pkgname=delightviewer-git`, version from
`git describe`) and it `provides=delightviewer`. `pdfium-binaries`,
`wl-clipboard`, `glib2`, `vulkan-icd-loader` and `xdg-desktop-portal` are
optdepends, for the features listed under Requirements. Nothing needs a
post-install script; pacman's own hooks rebuild the desktop, MIME and icon
caches.

**Anywhere else, no root.**

```sh
cargo build --release
bash build/install.sh
```

That drops the binary in `~/.local/bin`, the desktop entry in
`~/.local/share/applications`, the icon in
`~/.local/share/icons/hicolor` (the SVG under `scalable/apps`, plus 48/128/256
PNGs), the MIME file in
`~/.local/share/mime/packages`, and runs `update-mime-database` and
`update-desktop-database` if they exist. Re-running it is a no-op that
overwrites in place.

### Desktop and MIME integration

- `build/delightviewer.desktop` — the entry has to keep that exact basename,
  because `delightviewer` is also the Wayland `app_id` the window sets, and
  that match is the whole mechanism by which a compositor pairs the window
  with the icon. `Exec` takes `%F`, so a file manager can hand over a whole
  selection: the first file opens and the arrows walk the rest. Two actions
  ride along: **Edit** (`--edit`) and **Play** (`--autoplay`), so a file
  manager's context menu can offer all three.
- `MimeType=` is generated from `OPENABLE_EXTENSIONS` in
  `crates/dlv-doc/src/siblings.rs` — every still, RAW, container, model, gcode
  and font spelling the viewer indexes.
- `build/delightviewer.xml` fills the gaps a stock shared-mime-info leaves:
  `model/x-ply`, `video/x-yuv4mpeg`, `audio/x-caf`, `audio/x-w64`, and the
  `.gco`/`.g` spellings added to the existing `text/x.gcode`. Everything else —
  `model/stl`, `model/obj`, `model/3mf`, `image/jxl`, `image/qoi`,
  `image/x-exr`, the camera RAWs — is already upstream and is not repeated.
- `build/delightviewer.svg` is the icon, hand-drawn on a 48-unit grid, and
  `build/icons/delightviewer-{48,128,256}.png` are `rsvg-convert` renders of it
  checked in beside it. Some launchers only read the sized directories and
  ignore `scalable/apps` entirely, which is how the window ends up wearing a
  generic icon; three files under 6 KB are a better answer than making the
  installer depend on a rasterizer.

## Usage

```sh
delightviewer <file>      # open a file; ←/→ walk its folder
delightviewer <folder>    # open the folder's first file
delightviewer a b c       # walk exactly these, in this order
delightviewer rtsp://…    # watch a live stream; view-only, reconnects itself
delightviewer -           # read an image from stdin — the screenshot pipe
delightviewer             # open with nothing in it; press o for a file
delightviewer --export <file>…   # batch, no window; --help lists the modes
delightviewer --help | --version
```

With several paths, a folder among them adds its files in its place, not its
subfolders. A named file that does not exist is an error; no file at all is the
blank window. A stream and stdin each open on their own, never with other
paths.

The first window takes the picture's shape for a PNG, JPEG, WebP or GIF, at up
to 70% of the monitor; anything else opens at 875×600. A compositor window rule
overrides both, and moving to another file never resizes the window.

The open file reloads when another program changes it, keeping the zoom, the
page and a model's camera. Video and audio are not reloaded. Unsaved edits hold
the reload back until they are saved or dropped. The folder is watched too, so
a new file in it is one arrow away; a list from the command line or from
delightfile stays as it was given.

The edit layer is kept in `$XDG_DATA_HOME/delightviewer/edits/` for stills,
animated images, PDFs, SVGs, video and audio: annotations, crop, grade, turn and
straighten, trims, cuts and gain. It is keyed by the file's content, so it
follows a rename, and it comes back when edit mode opens. PDF form answers and
edits on a 3D model are not kept, so leaving a file with either still asks
first. When `o` opens another file, that question comes after you pick one,
not before.

Four batch modes run without a window: `--export` bakes each still's stored edit
into a JPEG, `--paste-look` applies the copied look to each still,
`--clear-edits` forgets stored edits and `--has-edits` lists the files that have
one.

A live stream is a monitor, not a clip: it plays on open (with sound — `m`
mutes), play/pause and volume still work, and pausing freezes the frame while
resume rejoins the *present* rather than replaying what was missed. Everything
seek-shaped — the bar, `[`/`]`, `,`/`.`, jkl shuttle — is inert, edit mode is
refused, and a dropped stream (a camera rebooting) reconnects by itself. The
window title shows the host, never the URL's credentials.

In stdin mode nothing goes to the screenshots folder unless you save it:
`s s` / `Ctrl+s` write there (`$SYSTEM_SCREENSHOT_DIR`, else
`~/Pictures/Screenshots`), and `Enter` or `Ctrl+c` put the result on the
clipboard and quit. The picture and what was drawn on it are kept for a day in
`~/.cache/delightviewer/screenshots`, so the window closes without asking, and
opening the picture from there brings the session back as it was left.

Flags:

| Flag | Effect |
| --- | --- |
| `--edit` | open in edit mode, ready to annotate |
| `--info` | open with the info bar showing |
| `--autoplay` | start playback on launch for a video or audio file (navigating to another file never autoplays) |

## Keys

The default bindings, in view mode and everywhere:

| Key | Does |
| --- | --- |
| `?` | show the full keymap |
| `q` | quit |
| `Esc` | put away what is on top (a question, a card, edit mode, the zoom, the info bar); quit when nothing is left |
| `o` | open another file with the desktop's own chooser |
| `f` | fullscreen |
| `←` / `→`, `Home` / `End` | previous / next file, first / last |
| `PgUp` / `PgDn` | back / forward 10 files |
| `=` (or `+`) / `-`, `z`, `1`–`4` | zoom in / out, fit to window, 100% to 400% |
| `0` | reset all edits; with none, fit to window |
| `k` | play / pause |
| `Space` | play / pause; on a transparent picture it cycles the background, on a model the wireframe |
| `j` / `l` | shuttle back / forward |
| `,` / `.`, `<` / `>` | step a frame, skip 10 s |
| `[` / `]` | previous / next chapter, or the file's ends when it has none; in edit mode, the marks: in, out, cut edges |
| `m`, `L` | mute, loop |
| `↑` / `↓` | volume (in edit mode, the clip's own gain); `Shift+↑` / `Shift+↓` work everywhere |
| `i` / `I` | info bar — name, format, size and dates — and the full table behind it, EXIF and all |
| `w` / `W` | a model's section plane (x, y, z, off), and flip which side is cut away |
| `y` / `Y` | copy the picture (the path, for anything that is not a still) / copy the path |
| `d` or `Del` | move to the trash |
| `D` or `Ctrl+Del` | delete permanently, after asking |
| `u` / `U` | undo the trash while its notice is up, otherwise the last edit / redo |
| `Ctrl+z`; `Ctrl+r`, `Ctrl+Shift+z`, `Ctrl+y` | undo; redo |
| `r` / `R` | rename, rename from scratch (keeps the extension) |
| `Tab` | toggle edit mode; any tool key enters it too |
| `v a c x g n` | pan, arrow, crop, pixelate, grade, signature |
| `b e h p t` | box, ellipse, highlight, pen, text |
| `N` | adopt a new signature, drawn or typed |
| `s s` | save a new version, `<name>-vN` beside the original |
| `s p`, `s j`, `s a`, `s w`, `s g`, `s m`, `s d`, `s v` | export PNG, JPEG, AVIF, WebP (WebM for a clip), GIF, MP4, PDF, SVG; the card that `s` opens lists only what the file can become |
| `s f` | save the frame on screen as a still |
| `s y`, `s .`, `s o` | export to the clipboard, repeat the last export, save and show it in the file manager |
| `s` then a capital | the same save with its settings open: `s S` is Save as…, `s J` a JPEG with its settings |
| `S`, `Alt+s`, `Alt+S` | save as…, save this frame, save this frame as… |
| `Ctrl+s` | overwrite in place |
| `Ctrl+p` | print — printer, copies, pages, paper, two-sided; actual size unless Fit page is chosen; a PDF's pages are drawn as they are on screen, edits included, and the printer gets those pictures |
| `Ctrl+Shift+c` / `Ctrl+Shift+v` | copy the look (the grade and finish, not the crop or marks) / paste it onto another picture |
| `Enter`, `Ctrl+c` | in a stdin screenshot session, copy the result and quit |

On a G-code print the transport keys play the toolpath in print order: `,` /
`.` step one command, `<` / `>` ten layers, `PgUp` / `PgDn` one layer, and
`[` / `]` jump to the ends.

In edit mode these take over:

| Key | Does |
| --- | --- |
| `1`–`9` | color; with the crop tool, type an aspect ratio |
| `=` (or `+`) / `-` | thicker / thinner stroke |
| `0` | reset all edits; with the crop tool, the crop, and pressed twice the straighten too |
| `Enter` | apply / commit |
| `Del`, `Backspace`, `d`, `D` | delete the selected annotations |
| `r` / `R` | rotate 90° clockwise / counterclockwise |
| `H` / `V` | flip left to right / top to bottom |
| `w` | white balance from a point (on a model, still the section plane) |
| `C` | clipping warnings |
| arrows | with the crop tool, move that edge 10 px (`Shift` 1 px, `Ctrl` 100 px, `Alt` grows it back); with the grade panel, its rows and values; on a PDF, `↑` / `↓` turn pages; otherwise as in view mode |
| `,` / `.` | with the crop tool on a still, straighten or keystone a step (`<` / `>` ten steps); otherwise as in view mode |
| `/` | with the crop tool, switch `,` / `.` between rotate, vertical keystone and horizontal keystone |
| `\` | level along a line you draw; two lines set the picture upright |
| `X` | with the crop tool, lock the aspect ratio |
| `i` / `o` | set the trim's in / out point |
| `;` / `'` | start / end a cut at the playhead |

With the grade panel open:

| Key | Does |
| --- | --- |
| `↑` / `↓` | previous / next row |
| `←` / `→` | change the value (`Shift` finer, `Ctrl` coarser) |
| `PgUp` / `PgDn`, `Home` / `End` | previous / next section, first / last row |
| `Enter` | type a value |
| `0` | reset the row; pressed twice, the whole look |
| `Backspace`, `Del` | reset the row |
| `\` | hold, or tap, to see the picture without the look |
| `Ctrl+c` / `Ctrl+v` | copy / paste the look |

In a PDF:

| Key | Does |
| --- | --- |
| `↑` / `↓`, `PgUp` / `PgDn` | previous / next page |
| `Home` / `End` | first / last page |
| `/`, `Ctrl+f` | find in the document |
| `Ctrl+a`, `Ctrl+c` | select all text on the page, copy the selection |

Press `?` in the app for the same map as it stands: the overlay is generated
from the live keymap, so it shows your overrides rather than these defaults.

### `keymap.toml`

Overrides load from `$XDG_CONFIG_HOME/delightviewer/keymap.toml`, falling back
to `~/.config/delightviewer/keymap.toml`. A missing file is the normal case.

The file is `[context]` tables of `"chord" = "command"`:

```toml
[global]
"ctrl+q" = "quit"

[view]
"ctrl+g g" = "first-sibling"
"ctrl+g G" = "last-sibling"

[edit]
"ctrl+s" = "save"
```

- Contexts are `global`, `view`, `edit`, `pdf` and `grade` (the grade panel),
  matched most-specific-first at lookup time.
- A chord is `ctrl+`/`shift+`/`alt+` prefixes and a key name; modifier names
  are case-insensitive but the key is **not** — `g` and `G` are different
  bindings, and a capital letter carries Shift by itself.
- A sequence is chords separated by spaces: `"ctrl+g g"`. A key that is bound
  on its own fires on the first press, so a sequence has to start with a key
  that is not; `g` is the grade panel, which is why `"g g"` would never fire.
- Command names are the canonical hyphenated ones (`zoom-fit`, `next-sibling`,
  `toggle-info`, `quit`, …).
- A binding replaces the default for that sequence in that context.
- `j k l [ ]` and their shifted forms are reserved for transport: outside
  `[global]`, an override whose first key is one of them is rejected.
- Anything unparseable — an unknown context, an unknown command, a bad chord —
  is reported as a warning at startup rather than silently dropped.

## delightfile integration

Opened from delightfile, `←`/`→` walk the files as delightfile showed them: its
sort, filter or search, not the folder by name. It leaves that listing in the
file `$DELIGHTFILE_ROWS` names, each path ending in a NUL; any program that sets
the variable gets the same.

## yazi integration

Opening from yazi is the intended path, and it is also faster: the viewer looks
up yazi's own preview thumbnail for the file and shows it while the real decode
runs.

Add an opener in `yazi.toml`:

```toml
[opener]
delightviewer = [
	{ run = 'setsid delightviewer --autoplay "$1" >/dev/null 2>&1', orphan = true, desc = "Open", for = "linux" },
]
delightviewer-edit = [
	{ run = 'setsid delightviewer --edit "$1" >/dev/null 2>&1', orphan = true, desc = "Edit", for = "linux" },
]
```

`setsid` and `orphan = true` are what keep the viewer alive after yazi's own
process group goes away. On Hyprland with uwsm, wrap the command so the app
lands in its own systemd scope instead:

```toml
{ run = 'setsid uwsm-app -- delightviewer --autoplay "$1" >/dev/null 2>&1', orphan = true, desc = "Open", for = "linux" },
```

Then point the mime rules at it:

```toml
# Models, gcode and fonts have to match by name and come before any "text/*"
# rule: an .obj and a .ply are text/plain, an .stl and a .3mf are
# application/octet-stream, a .gcode is text/plain to every detector on the
# machine, and a .ttf is font/ttf to one and application/octet-stream to the
# next.
[[open.prepend_rules]]
url = "*.{stl,STL,obj,OBJ,ply,PLY,3mf,3MF}"
use = ["delightviewer", "reveal"]

[[open.prepend_rules]]
url = "*.{gcode,GCODE,gco,GCO}"
use = ["delightviewer", "edit", "open", "reveal"]

[[open.prepend_rules]]
url = "*.{ttf,TTF,otf,OTF,ttc,TTC}"
use = ["delightviewer", "open", "reveal"]

[[open.prepend_rules]]
mime = "image/*"
use = ["delightviewer", "delightviewer-edit", "reveal"]

[[open.prepend_rules]]
mime = "video/*"
use = ["delightviewer", "delightviewer-edit", "reveal"]

[[open.prepend_rules]]
mime = "audio/*"
use = ["delightviewer", "delightviewer-edit", "reveal"]

[[open.prepend_rules]]
mime = "application/pdf"
use = ["delightviewer", "delightviewer-edit", "reveal"]
```

## Self-test hooks

Three environment variables drive and inspect the viewer without an
input-injection stack — this is how the screenshots above are taken and how
behavior is verified in review.

| Variable | Meaning |
| --- | --- |
| `DLV_DEBUG_CMDS` | a comma-separated script, one step per interval, run once the window is on screen |
| `DLV_DEBUG_INTERVAL_MS` | milliseconds between steps (default 200) |
| `DLV_DEBUG_SHOT` | a path prefix: one PNG of the real framebuffer per step |

```sh
DLV_DEBUG_INTERVAL_MS=700 DLV_DEBUG_SHOT=/tmp/shot \
DLV_DEBUG_CMDS="zoom_in,zoom_in,page_down,zoom_fit,quit" \
  delightviewer fixtures/n-doc-3p.pdf
```

A step is any command name — both the shell-friendly `zoom_in` and the
canonical `zoom-in` that `keymap.toml` uses — optionally with `=arg` for the
commands that open a field (`rename=new.png`, `type=hello`). Beyond commands
there are steps for the things a keystroke cannot express: `tap`,
`drag=x1:y1:x2:y2` and `handdrag=x1:y1:x2:y2` (colons, since a comma ends the
step), `swipe=<points>`, `dismiss=<points>`,
`pagedrag=`/`pagedrop=<points>`, `section=<0..1>`, `cutdrag=<dx>:<dy>`,
`menu=x:y`, and `chord` to hold the `s` which-key card open. An unknown step
warns and is skipped.

## License

GPL-3.0-or-later. The vendored `dv-*` crates carry the same license.

The Caveat typeface in `crates/dlv-doc/assets/fonts/caveat/` is under the SIL
Open Font License 1.1 — see `OFL.txt` beside it.
