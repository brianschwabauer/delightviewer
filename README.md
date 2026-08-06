# delightviewer

A native quick-look-style media viewer for Wayland (Arch/Hyprland), launched
from yazi. Images, animated stills, video, audio, PDF and SVG, with a
Carousel-style gesture system.

`PLAN.md` is the source of truth for scope, architecture and progress.

## Building

```sh
cargo build --release
```

The workspace takes `dv-media`, `dv-playback` and `dv-export` from
`../delightvideo` by path, so that checkout has to be a sibling of this one.

## PDF support: `libpdfium.so`

PDF rendering is pdfium, **dynamically linked at runtime**. Nothing is linked at
build time, so the viewer builds and everything except PDF runs on a machine
that has no pdfium at all; opening a PDF without one shows

> PDF support needs libpdfium — see README

and nothing else breaks.

The library is looked for in this order:

1. `$DLV_PDFIUM_LIB` — an explicit path to the `.so`.
2. `~/.local/lib/delightviewer/libpdfium.so`
3. `target/libpdfium.so` in this checkout.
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

A newer pdfium works too — bump the `pdfium_NNNN` feature to match, or leave it
where it is and accept that any API added after 7881 is invisible (the viewer
uses page count, page size and page render, none of which move).

## Self-test hooks

Three environment variables drive and inspect the viewer without an
input-injection stack; see `PLAN.md` §8.

```sh
DLV_DEBUG_INTERVAL_MS=700 DLV_DEBUG_SHOT=/tmp/shot \
DLV_DEBUG_CMDS="zoom_in,zoom_in,page_down,zoom_fit,quit" \
  delightviewer fixtures/n-doc-3p.pdf
```

## Fixtures

`fixtures/` holds the generated files the tests assert against — images and
animated stills from `ffmpeg -f lavfi`, a three-page PDF from `groff -Tpdf`, and
a hand-written SVG. They are checked in because the tests name them.

## License

GPL-3.0-or-later.
