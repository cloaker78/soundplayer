#!/usr/bin/env bash
# Packs target/release/soundplayer into dist/Soundplayer-x86_64.AppImage.
#
# Usage, after `cargo build --release`:
#   APPIMAGETOOL=/path/to/appimagetool packaging/build-appimage.sh
# appimagetool: https://github.com/AppImage/appimagetool/releases
#
# Only the binary goes in. libpipewire comes from the host, which has to run
# PipeWire anyway, and GL, Wayland and X11 are loaded from the host at runtime.
set -euo pipefail
cd "$(dirname "$0")/.."

tool=${APPIMAGETOOL:-appimagetool}
[[ $tool == */* ]] && tool=$(realpath "$tool")
bin=target/release/soundplayer
appdir=target/AppDir
out=dist/Soundplayer-x86_64.AppImage
# Lets AppImage managers (Gear Lever, AppImageUpdate) update it too.
update_info="gh-releases-zsync|cloaker78|soundplayer|continuous|Soundplayer-x86_64.AppImage.zsync"

[[ -x $bin ]] || { echo "build first: cargo build --release" >&2; exit 1; }

rm -rf "$appdir"
install -Dm755 "$bin" "$appdir/usr/bin/soundplayer"
install -Dm644 packaging/soundplayer.desktop "$appdir/usr/share/applications/soundplayer.desktop"
install -Dm644 packaging/soundplayer.svg "$appdir/usr/share/icons/hicolor/scalable/apps/soundplayer.svg"
install -Dm644 packaging/soundplayer.png "$appdir/usr/share/icons/hicolor/256x256/apps/soundplayer.png"
ln -s usr/bin/soundplayer "$appdir/AppRun"
ln -s usr/share/applications/soundplayer.desktop "$appdir/soundplayer.desktop"
ln -s usr/share/icons/hicolor/256x256/apps/soundplayer.png "$appdir/soundplayer.png"
ln -s soundplayer.png "$appdir/.DirIcon"

mkdir -p dist
rm -f "$out" "$out.zsync"
(cd dist && ARCH=x86_64 "$tool" -u "$update_info" "../$appdir" "$(basename "$out")")
echo "built $out"
