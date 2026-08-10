# Maintainer: Brian Schwabauer <brian@showandtour.com>
#
# Builds the checkout this file sits in — `makepkg -si` from the repo root,
# no clone and no tarball. That is why `source` is empty and every function
# works out of "$startdir": a `git+file://` source would copy the tree into
# $srcdir on every build and throw away the incremental target/ dir with it.
pkgname=delightviewer-git
pkgver=0.1.0
pkgrel=1
pkgdesc="Quick-look-style media viewer for Wayland — stills, video, audio, PDF, 3D models and fonts"
arch=('x86_64' 'aarch64')
url="https://github.com/brianschwabauer/delightviewer"
license=('GPL-3.0-or-later')
# ffmpeg carries the libav* the build links against and the CLI the exports
# shell out to; alsa-lib is cpal's backend.
depends=('ffmpeg' 'alsa-lib' 'gcc-libs' 'glibc')
makedepends=('cargo' 'git')
optdepends=(
    'pdfium-binaries: PDF rendering'
    'wl-clipboard: copy image and copy path'
    'glib2: trash and untrash via gio'
    'vulkan-icd-loader: the Vulkan backend wgpu wants on Linux'
    'xdg-desktop-portal: the file chooser behind `o`'
)
provides=('delightviewer')
conflicts=('delightviewer')
source=()

pkgver() {
    cd "$startdir"
    # The usual -git form, degrading to the workspace version plus a commit
    # count when there is no tag yet (which is the current state).
    git describe --long --tags 2>/dev/null |
        sed 's/^v//;s/\([^-]*-g\)/r\1/;s/-/./g' ||
        printf "0.1.0.r%s.g%s" \
            "$(git rev-list --count HEAD)" "$(git rev-parse --short HEAD)"
}

prepare() {
    cd "$startdir"
    cargo fetch --locked --target "$(rustc -vV | sed -n 's/host: //p')"
}

build() {
    cd "$startdir"
    export RUSTUP_TOOLCHAIN=stable
    export CARGO_TARGET_DIR=target
    cargo build --release --locked
}

check() {
    cd "$startdir"
    export RUSTUP_TOOLCHAIN=stable
    export CARGO_TARGET_DIR=target
    # The vendored dv-* media tests want these; they skip cleanly without,
    # but generating them is one ffmpeg run and makes the check real.
    bash build/test-assets.sh >/dev/null || true
    cargo test --workspace --release --locked
}

package() {
    cd "$startdir"
    install -Dm755 target/release/delightviewer "$pkgdir/usr/bin/delightviewer"
    # The basename has to stay `delightviewer.desktop` — it is the window's
    # Wayland app_id, which is how the compositor finds the icon.
    install -Dm644 build/delightviewer.desktop \
        "$pkgdir/usr/share/applications/delightviewer.desktop"
    install -Dm644 build/delightviewer.svg \
        "$pkgdir/usr/share/icons/hicolor/scalable/apps/delightviewer.svg"
    # The bitmaps too: some launchers only read the sized directories, and the
    # scalable SVG alone left the window with a generic icon.
    for size in 48 128 256; do
        install -Dm644 "build/icons/delightviewer-$size.png" \
            "$pkgdir/usr/share/icons/hicolor/${size}x${size}/apps/delightviewer.png"
    done
    install -Dm644 build/delightviewer.xml \
        "$pkgdir/usr/share/mime/packages/delightviewer.xml"
    install -Dm644 LICENSE "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
    install -Dm644 README.md "$pkgdir/usr/share/doc/$pkgname/README.md"
    # No .install file: pacman's own hooks run update-desktop-database,
    # update-mime-database and gtk-update-icon-cache.
}
