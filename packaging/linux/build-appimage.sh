#!/usr/bin/env bash
# Build a portable Tide AppImage.
#
#   packaging/linux/build-appimage.sh                # target/release -> target/appimage
#   packaging/linux/build-appimage.sh --appdir-only  # stop before appimagetool
#
# appimagetool is not vendored. This script looks it up in --appimagetool,
# $APPIMAGETOOL, PATH and <repo>/tools/appimagetool. Get a build from
# https://github.com/AppImage/appimagetool/releases and `chmod +x` it.
set -eu
set -o pipefail

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
REPO_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/../.." && pwd)

PKG=Tide
BINDIR="$REPO_ROOT/target/release"
OUT="$REPO_ROOT/target/appimage"
VERSION=''
APPIMAGETOOL=${APPIMAGETOOL:-}
APPDIR_ONLY=0
INCLUDE_GUI=1

say() { printf '%s\n' "$*"; }
warn() { printf '%s: %s\n' "$PKG" "$*" >&2; }
die() { printf '%s: error: %s\n' "$PKG" "$*" >&2; exit 1; }

usage() {
	cat <<'EOF'
Usage: build-appimage.sh [OPTIONS]

  --version VER        Version string in the file name (default: from Cargo.toml)
  --bindir DIR         Release binaries (default: <repo>/target/release)
  --out DIR            Output directory (default: <repo>/target/appimage)
  --appimagetool PATH  Path to appimagetool (default: $APPIMAGETOOL, then PATH)
  --appdir-only        Build only Tide.AppDir, do not run appimagetool
  --no-gui             Do not require tide-gui (headless AppDir)
  -h, --help           This help

On systems without FUSE (containers, some minimal sessions) the produced
AppImage runs with:

    ./Tide-<version>-x86_64.AppImage --appimage-extract-and-run

or after `./Tide-<version>-x86_64.AppImage --appimage-extract` by executing
squashfs-root/AppRun.
EOF
}

while [ $# -gt 0 ]; do
	case "$1" in
		--version)      [ $# -ge 2 ] || die '--version needs a value'; VERSION=$2; shift 2 ;;
		--bindir)       [ $# -ge 2 ] || die '--bindir needs a value'; BINDIR=$2; shift 2 ;;
		--out)          [ $# -ge 2 ] || die '--out needs a value'; OUT=$2; shift 2 ;;
		--appimagetool) [ $# -ge 2 ] || die '--appimagetool needs a value'; APPIMAGETOOL=$2; shift 2 ;;
		--appdir-only)  APPDIR_ONLY=1; shift ;;
		--no-gui)       INCLUDE_GUI=0; shift ;;
		-h|--help)      usage; exit 0 ;;
		*) die "unknown option: $1 (try --help)" ;;
	esac
done

if [ -z "$VERSION" ]; then
	VERSION=$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\(.*\)"[[:space:]]*$/\1/p' \
		"$REPO_ROOT/Cargo.toml" | head -n 1)
	[ -n "$VERSION" ] || VERSION=0.0.0
fi

case "$(uname -m)" in
	x86_64|amd64)  AI_ARCH=x86_64 ;;
	aarch64|arm64) AI_ARCH=aarch64 ;;
	*) die "unsupported architecture for AppImage: $(uname -m)" ;;
esac

[ -d "$BINDIR" ] || die "binary directory not found: $BINDIR
Build first: packaging/scripts/build-release.sh"

for bin in tided tide tide-host; do
	[ -f "$BINDIR/$bin" ] || die "missing $bin in $BINDIR"
done
if [ "$INCLUDE_GUI" -eq 1 ] && [ ! -f "$BINDIR/tide-gui" ]; then
	warn 'tide-gui not found; the AppImage will start the daemon instead of the GUI'
	INCLUDE_GUI=0
fi

mkdir -p "$OUT"
OUT=$(CDPATH='' cd -- "$OUT" && pwd)
APPDIR="$OUT/$PKG.AppDir"
case "$APPDIR" in
	"$OUT"/*) : ;;
	*) die "refusing to clean unexpected AppDir path: $APPDIR" ;;
esac
rm -rf -- "$APPDIR"

say "Building AppDir for $PKG $VERSION ($AI_ARCH)"
mkdir -p "$APPDIR/usr/bin" \
	"$APPDIR/usr/share/icons/hicolor/scalable/apps" \
	"$APPDIR/usr/share/applications" \
	"$APPDIR/usr/share/mime/packages"

install -m 0755 "$BINDIR/tided" "$APPDIR/usr/bin/tided"
install -m 0755 "$BINDIR/tide" "$APPDIR/usr/bin/tide"
install -m 0755 "$BINDIR/tide-host" "$APPDIR/usr/bin/tide-host"
if [ "$INCLUDE_GUI" -eq 1 ]; then
	install -m 0755 "$BINDIR/tide-gui" "$APPDIR/usr/bin/tide-gui"
fi

# The scalable icon is the primary one and doubles as the bundle icon. A
# raster copy is made only when a converter exists, because some launchers and
# `appimagetool` versions prefer one.
install -m 0644 "$SCRIPT_DIR/tide.svg" "$APPDIR/tide.svg"
install -m 0644 "$SCRIPT_DIR/tide.svg" \
	"$APPDIR/usr/share/icons/hicolor/scalable/apps/tide.svg"
cp "$APPDIR/tide.svg" "$APPDIR/.DirIcon"

if command -v rsvg-convert >/dev/null 2>&1; then
	rsvg-convert -w 256 -h 256 "$APPDIR/tide.svg" -o "$APPDIR/tide.png"
elif command -v inkscape >/dev/null 2>&1; then
	inkscape "$APPDIR/tide.svg" --export-type=png \
		--export-filename="$APPDIR/tide.png" -w 256 -h 256 >/dev/null 2>&1 || true
fi

install -m 0644 "$SCRIPT_DIR/tide-mime.xml" \
	"$APPDIR/usr/share/mime/packages/tide-mime.xml"

# The shipped desktop file is used as-is: AppRun puts usr/bin on PATH, so
# `tide-gui` in Exec= resolves inside the bundle.
install -m 0644 "$SCRIPT_DIR/tide.desktop" "$APPDIR/tide.desktop"
install -m 0644 "$SCRIPT_DIR/tide.desktop" \
	"$APPDIR/usr/share/applications/tide.desktop"

# AppRun is the AppImage's real entry point; the desktop environment hands it
# whatever field codes the .desktop file declared.
cat > "$APPDIR/AppRun" <<'APPRUN'
#!/bin/sh
# Tide AppImage entry point. The bundle stays read-only: state lives in the
# normal XDG locations, resolved by tided itself.
set -eu

case "$0" in
	/*) HERE=$(dirname -- "$0") ;;
	*)  HERE=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd) ;;
esac

APPDIR=$HERE
export APPDIR
export PATH="$HERE/usr/bin:$PATH"

GUI="$HERE/usr/bin/tide-gui"
CLI="$HERE/usr/bin/tide"
DAEMON="$HERE/usr/bin/tided"

# No argument, or a tide:// link: that is a request for the UI.
if [ $# -eq 0 ]; then
	if [ -x "$GUI" ]; then
		exec "$GUI"
	fi
	exec "$DAEMON"
fi

case "$1" in
	tide://*)
		if [ -x "$GUI" ]; then
			exec "$GUI" "$@"
		fi
		exec "$CLI" add "$1"
		;;
esac

# Everything else is CLI usage: ./Tide.AppImage ls, add, ping, pause, ...
exec "$CLI" "$@"
APPRUN
chmod 0755 "$APPDIR/AppRun"

if [ "$APPDIR_ONLY" -eq 1 ]; then
	say "AppDir ready: $APPDIR"
	say "Run it with:  $APPDIR/AppRun"
	exit 0
fi

if [ -z "$APPIMAGETOOL" ]; then
	if command -v appimagetool >/dev/null 2>&1; then
		APPIMAGETOOL=$(command -v appimagetool)
	elif [ -x "$REPO_ROOT/tools/appimagetool" ]; then
		APPIMAGETOOL="$REPO_ROOT/tools/appimagetool"
	fi
fi

if [ -z "$APPIMAGETOOL" ] || [ ! -x "$APPIMAGETOOL" ]; then
	die "appimagetool not found.
Download it from https://github.com/AppImage/appimagetool/releases, then either
  APPIMAGETOOL=/path/to/appimagetool $0
or rerun with --appdir-only and pack $APPDIR yourself.
Alternatively build a static or distro package (see packaging/README.md)."
fi

TARGET="$OUT/$PKG-$VERSION-$AI_ARCH.AppImage"
say "Packing with $APPIMAGETOOL"
ARCH="$AI_ARCH" "$APPIMAGETOOL" --no-appstream "$APPDIR" "$TARGET"
[ -f "$TARGET" ] || die 'appimagetool did not produce an AppImage'
chmod 0755 "$TARGET"

say ''
say "Built $TARGET ($(du -h "$TARGET" | cut -f1))"
say 'Run it:'
say "  $TARGET"
say 'On systems without FUSE (containers, minimal Wayland sessions):'
say "  $TARGET --appimage-extract-and-run"
