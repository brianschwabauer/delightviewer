#!/usr/bin/env bash
# Install delightviewer into $HOME — the no-root, no-package path. Everything
# lands under ~/.local, and re-running is safe: files are overwritten in place
# and the databases are rebuilt.
#
#   cargo build --release
#   bash build/install.sh
#
# Uninstall is `rm` of the paths this prints, then the same two database
# refreshes.
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
bin="$repo/target/release/delightviewer"

data="${XDG_DATA_HOME:-$HOME/.local/share}"
bindir="$HOME/.local/bin"

if [[ ! -x $bin ]]; then
    echo "no release binary at $bin — run: cargo build --release" >&2
    exit 1
fi

install -Dm755 "$bin" "$bindir/delightviewer"
# The basename has to stay `delightviewer.desktop`: it is the Wayland app_id
# the window sets, and that match is what pairs the window with the icon.
install -Dm644 "$repo/build/delightviewer.desktop" \
    "$data/applications/delightviewer.desktop"
install -Dm644 "$repo/build/delightviewer.svg" \
    "$data/icons/hicolor/scalable/apps/delightviewer.svg"
# …and the same icon as bitmaps, because some launchers and taskbars only
# look in the sized directories and leave the scalable one alone. Checked in
# rather than rendered here: three files under 6 KB beat a dependency on
# rsvg-convert at install time.
for size in 48 128 256; do
    install -Dm644 "$repo/build/icons/delightviewer-$size.png" \
        "$data/icons/hicolor/${size}x${size}/apps/delightviewer.png"
done
install -Dm644 "$repo/build/delightviewer.xml" \
    "$data/mime/packages/delightviewer.xml"

echo "installed:"
echo "  $bindir/delightviewer"
echo "  $data/applications/delightviewer.desktop"
echo "  $data/icons/hicolor/scalable/apps/delightviewer.svg"
echo "  $data/icons/hicolor/{48x48,128x128,256x256}/apps/delightviewer.png"
echo "  $data/mime/packages/delightviewer.xml"

# Each of these is optional — a machine without it just keeps a slightly stale
# database until something else rebuilds it.
if command -v update-mime-database >/dev/null 2>&1; then
    update-mime-database "$data/mime"
    echo "refreshed mime database"
fi
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$data/applications"
    echo "refreshed desktop database"
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -qtf "$data/icons/hicolor" 2>/dev/null || true
fi

case ":$PATH:" in
*":$bindir:"*) ;;
*) echo "note: $bindir is not on PATH" ;;
esac
