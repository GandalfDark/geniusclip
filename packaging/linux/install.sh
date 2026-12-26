#!/bin/sh
# Installs what a package holds besides its own metadata.
#   packaging/linux/install.sh <built binary> <prefix, e.g. $pkgdir/usr>
set -eu
here=$(dirname "$0")
root=$here/../..
install -Dm755 "$1" "$2/bin/geniusclip"
install -Dm644 "$here/com.geniusclip.app.desktop" "$2/share/applications/com.geniusclip.app.desktop"
for s in 32x32:32x32 128x128:128x128 128x128@2x:256x256 icon:512x512; do
    install -Dm644 "$root/src-tauri/icons/${s%%:*}.png" "$2/share/icons/hicolor/${s##*:}/apps/com.geniusclip.app.png"
done
install -Dm644 "$root/LICENSE" "$2/share/licenses/geniusclip/LICENSE"
