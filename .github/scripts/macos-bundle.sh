#!/bin/bash
# Builds a self-contained, ad-hoc signed Blackbody.app from a finished meson
# build and Homebrew's GTK4/libadwaita. Fork-only CI helper (see
# .github/workflows/build.yml).
#
# Usage: macos-bundle.sh <meson build dir> <output .app path> <version>
set -euo pipefail

BUILD="$1"
VERSION="$3"
mkdir -p "$(dirname "$2")"
APP="$(cd "$(dirname "$2")" && pwd)/$(basename "$2")"
SRC="$(cd "$(dirname "$0")/../.." && pwd)"
BREW="$(brew --prefix)"

CONTENTS="$APP/Contents"
MACOS="$CONTENTS/MacOS"
FRAMEWORKS="$CONTENTS/Frameworks"
SHARE="$CONTENTS/Resources/share"
LOADERS_REL="lib/gdk-pixbuf-2.0/2.10.0/loaders"
LOADERS="$CONTENTS/Resources/$LOADERS_REL"

rm -rf "$APP"
mkdir -p "$MACOS" "$FRAMEWORKS" "$SHARE/glib-2.0/schemas" "$SHARE/icons" "$LOADERS"

# The binary and its resource bundle: main.rs looks for blackbody.gresource
# next to the executable.
cp "$BUILD/src/blackbody" "$MACOS/blackbody-bin"
cp "$BUILD/src/blackbody.gresource" "$MACOS/"

# Image loaders (SVG for icons, plus whatever else Homebrew installed).
cp "$BREW/$LOADERS_REL"/*.so "$LOADERS/"

# Loader cache with a placeholder for the bundle's location, filled in by
# the launcher at start-up (the bundle can live anywhere). Generated before
# the loaders are rewritten below, while they still load from Homebrew.
GDK_PIXBUF_MODULEDIR="$LOADERS" "$BREW/bin/gdk-pixbuf-query-loaders" \
    | sed "s|$CONTENTS/Resources|@RESOURCES@|g" \
    > "$CONTENTS/Resources/loaders.cache.in"

# Copy every Homebrew dylib the binary and loaders need into Frameworks and
# point them there. Loaders run inside blackbody-bin, so @executable_path
# works for them too.
loader_args=()
for l in "$LOADERS"/*.so; do loader_args+=(-x "$l"); done
dylibbundler -of -b -x "$MACOS/blackbody-bin" "${loader_args[@]}" \
    -d "$FRAMEWORKS" -p @executable_path/../Frameworks/ -s "$BREW/lib" </dev/null

# GSettings schemas: GTK's own plus the app's.
cp "$BREW"/share/glib-2.0/schemas/*.xml "$SHARE/glib-2.0/schemas/"
cp "$SRC/data/eu.nimmerfort.blackbody.gschema.xml" "$SHARE/glib-2.0/schemas/"
glib-compile-schemas "$SHARE/glib-2.0/schemas"

# Icon themes. Homebrew's share/icons holds symlinks into the Cellar: -L
# copies the files they point to. The copied caches would be stale, so
# they are rebuilt.
cp -RL "$BREW/share/icons/Adwaita" "$BREW/share/icons/hicolor" "$SHARE/icons/"
mkdir -p "$SHARE/icons/hicolor/scalable/apps"
cp "$SRC/data/eu.nimmerfort.blackbody.svg" "$SHARE/icons/hicolor/scalable/apps/"
for theme in "$SHARE/icons/Adwaita" "$SHARE/icons/hicolor"; do
    rm -f "$theme/icon-theme.cache"
    gtk4-update-icon-cache --force --quiet "$theme"
done
if [ -n "$(find "$SHARE/icons" -type l -print -quit)" ]; then
    echo "error: icon themes still contain symlinks" >&2
    exit 1
fi

# Launcher: set up the GTK environment, then run the real binary.
cat > "$MACOS/blackbody" <<'EOF'
#!/bin/bash
HERE="$(cd "$(dirname "$0")" && pwd)"
RES="$(cd "$HERE/../Resources" && pwd)"
CACHE="${TMPDIR:-/tmp}/blackbody-loaders-$UID.cache"
sed "s|@RESOURCES@|$RES|g" "$RES/loaders.cache.in" > "$CACHE"
export GDK_PIXBUF_MODULE_FILE="$CACHE"
export GDK_PIXBUF_MODULEDIR="$RES/lib/gdk-pixbuf-2.0/2.10.0/loaders"
export GSETTINGS_SCHEMA_DIR="$RES/share/glib-2.0/schemas"
export XDG_DATA_DIRS="$RES/share"
exec "$HERE/blackbody-bin" "$@"
EOF
chmod +x "$MACOS/blackbody"

# App icon from the SVG.
ICONSET="$(mktemp -d)/blackbody.iconset"
mkdir -p "$ICONSET"
for s in 16 32 128 256 512; do
    rsvg-convert -w $s -h $s "$SRC/data/eu.nimmerfort.blackbody.svg" -o "$ICONSET/icon_${s}x${s}.png"
    rsvg-convert -w $((s * 2)) -h $((s * 2)) "$SRC/data/eu.nimmerfort.blackbody.svg" -o "$ICONSET/icon_${s}x${s}@2x.png"
done
iconutil -c icns "$ICONSET" -o "$CONTENTS/Resources/blackbody.icns"

# Homebrew's libraries target the build machine's macOS, so the bundle
# needs at least that.
MIN_MACOS="$(sw_vers -productVersion | cut -d. -f1).0"
cat > "$CONTENTS/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>Blackbody</string>
    <key>CFBundleDisplayName</key><string>Blackbody</string>
    <key>CFBundleIdentifier</key><string>eu.nimmerfort.blackbody</string>
    <key>CFBundleExecutable</key><string>blackbody</string>
    <key>CFBundleIconFile</key><string>blackbody</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleVersion</key><string>$VERSION</string>
    <key>LSMinimumSystemVersion</key><string>$MIN_MACOS</string>
    <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF

# Ad-hoc signatures: Apple Silicon refuses to run unsigned code, and the
# dylib rewrites above invalidated Homebrew's signatures. Each Mach-O file is
# signed on its own; the bundle itself stays unsigned (the launcher is a
# script), which Gatekeeper accepts once the quarantine flag is removed.
for f in "$MACOS/blackbody-bin" "$FRAMEWORKS"/*.dylib "$LOADERS"/*.so; do
    codesign --force --sign - "$f"
    codesign --verify "$f"
done

# Smoke check: every Mach-O in the bundle resolves its libraries inside it.
if otool -L "$MACOS/blackbody-bin" "$FRAMEWORKS"/*.dylib "$LOADERS"/*.so \
    | grep -E "^\s+($BREW|/usr/local|/opt/homebrew)/"; then
    echo "error: bundle still references Homebrew libraries" >&2
    exit 1
fi
echo "Bundled $APP"
