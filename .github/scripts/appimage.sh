#!/bin/bash
# Builds Blackbody-<version>-x86_64.AppImage plus its .zsync file (for
# delta updates via AppImageUpdate) from a meson install tree, using
# linuxdeploy and its GTK plugin. Fork-only CI helper (see
# .github/workflows/build.yml); expects a Debian 13 system with the
# packages that job installs and a Rust toolchain on PATH.
#
# Usage: appimage.sh <version> <output dir>
set -euo pipefail

VERSION="$1"
OUT="$(mkdir -p "$2" && cd "$2" && pwd)"
SRC="$(cd "$(dirname "$0")/../.." && pwd)"
WORK="$(mktemp -d)"
APPDIR="$WORK/AppDir"
ID=eu.nimmerfort.blackbody

# Where AppImageUpdate looks for newer versions: the latest GitHub release
# of this fork.
UPDATE_INFO="gh-releases-zsync|pick2510|blackbody|latest|Blackbody-*-x86_64.AppImage.zsync"

# Build and install into the AppDir.
meson setup "$WORK/build" "$SRC" --prefix=/usr -Dbuildtype=release
ninja -C "$WORK/build"
# cargo.sh falls back to a debug build if its shell can't run it properly.
if [ ! -f "$WORK/build/target/release/blackbody" ]; then
    echo "error: no release build; did build-aux/cargo.sh run under bash?" >&2
    exit 1
fi
DESTDIR="$APPDIR" meson install -C "$WORK/build" --no-rebuild

# main.rs looks for the gresource at the absolute install path (the host's
# /usr/share/blackbody), then next to the executable: put it there.
cp "$APPDIR/usr/share/blackbody/blackbody.gresource" "$APPDIR/usr/bin/"

# Icon themes, so icons don't depend on what the host has installed.
mkdir -p "$APPDIR/usr/share/icons"
cp -r /usr/share/icons/Adwaita "$APPDIR/usr/share/icons/"
cp -rn /usr/share/icons/hicolor "$APPDIR/usr/share/icons/"

# The GTK plugin's AppRun hook sets GTK_THEME (unsupported by libadwaita,
# and it overrides the app's dark preference) and forces GDK_BACKEND=x11
# (no native Wayland). Hooks run in name order: this one undoes both.
mkdir -p "$APPDIR/apprun-hooks"
echo 'unset GTK_THEME GDK_BACKEND' > "$APPDIR/apprun-hooks/zz-blackbody.sh"

# Tools: linuxdeploy, its GTK plugin and AppImage output plugin. Inside
# containers there is no FUSE, so the AppImages extract themselves.
export APPIMAGE_EXTRACT_AND_RUN=1
TOOLS="$WORK/tools"
mkdir -p "$TOOLS"
base=https://github.com/linuxdeploy
curl -fsSL -o "$TOOLS/linuxdeploy" \
    "$base/linuxdeploy/releases/download/continuous/linuxdeploy-x86_64.AppImage"
curl -fsSL -o "$TOOLS/linuxdeploy-plugin-appimage" \
    "$base/linuxdeploy-plugin-appimage/releases/download/continuous/linuxdeploy-plugin-appimage-x86_64.AppImage"
curl -fsSL -o "$TOOLS/linuxdeploy-plugin-gtk.sh" \
    "https://raw.githubusercontent.com/linuxdeploy/linuxdeploy-plugin-gtk/master/linuxdeploy-plugin-gtk.sh"
chmod +x "$TOOLS"/*
export PATH="$TOOLS:$PATH"

cd "$OUT"
export ARCH=x86_64
export DEPLOY_GTK_VERSION=4
export LDAI_UPDATE_INFORMATION="$UPDATE_INFO"
export LDAI_OUTPUT="Blackbody-$VERSION-x86_64.AppImage"
export LINUXDEPLOY_OUTPUT_VERSION="$VERSION"
linuxdeploy --appdir "$APPDIR" \
    --executable "$APPDIR/usr/bin/blackbody" \
    --desktop-file "$APPDIR/usr/share/applications/$ID.desktop" \
    --icon-file "$APPDIR/usr/share/icons/hicolor/scalable/apps/$ID.svg" \
    --plugin gtk \
    --output appimage

test -f "$OUT/$LDAI_OUTPUT"
test -f "$OUT/$LDAI_OUTPUT.zsync"
rm -rf "$WORK"
ls -l "$OUT"
