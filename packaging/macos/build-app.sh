#!/usr/bin/env bash
# Assemble Tide.app for macOS.
#
#   packaging/macos/build-app.sh                    # native arch, universal if both targets exist
#   packaging/macos/build-app.sh --universal        # aarch64 + x86_64, lipo'd together
#   packaging/macos/build-app.sh --install-agent    # also install the launchd agent
#
# The bundle is the *GUI* bundle: Contents/MacOS/tide-gui is CFBundleExecutable.
# tided, tide and tide-host live next to it so tided's sibling lookup works and
# the browser native-messaging manifest can point straight into the .app.
set -eu
set -o pipefail

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
REPO_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/../.." && pwd)

APP_NAME=Tide
BUNDLE_ID=dev.tide.app
OUT="$REPO_ROOT/target/macos"
APP="$OUT/$APP_NAME.app"
BINDIR=''
VERSION=''
ARCHS=''
UNIVERSAL=0
NO_BUILD=0
SIGN_IDENTITY='-'   # '-' means ad-hoc signing; pass --sign "Developer ID ..." to notarise
INSTALL_AGENT=0
AGENT_BUNDLE_PATH='/Applications/Tide.app'

BINARIES='tided tide tide-host tide-gui'

say() { printf '%s\n' "$*"; }
warn() { printf '%s: %s\n' "$APP_NAME" "$*" >&2; }
die() { printf '%s: error: %s\n' "$APP_NAME" "$*" >&2; exit 1; }

usage() {
	cat <<'EOF'
Usage: build-app.sh [OPTIONS]

  --version VER        Version stamped into Info.plist (default: from Cargo.toml)
  --universal          Build/lipo for aarch64-apple-darwin + x86_64-apple-darwin
  --archs "A B"        Explicit rust target triples to combine
  --bindir DIR         Native binaries (default: <repo>/target/release)
  --out DIR            Output directory (default: <repo>/target/macos)
  --no-build           Assemble from whatever is already in target/
  --sign IDENTITY      codesign identity ("-" = ad-hoc, the default)
  --no-sign            Skip codesigning entirely
  --install-agent      Install and bootstrap the launchd agent for this user
  --app PATH           Bundle path recorded in the agent (default: /Applications/Tide.app)
  -h, --help           This help
EOF
}

while [ $# -gt 0 ]; do
	case "$1" in
		--version)       [ $# -ge 2 ] || die '--version needs a value'; VERSION=$2; shift 2 ;;
		--universal)     UNIVERSAL=1; shift ;;
		--archs)         [ $# -ge 2 ] || die '--archs needs a value'; ARCHS=$2; shift 2 ;;
		--bindir)        [ $# -ge 2 ] || die '--bindir needs a value'; BINDIR=$2; shift 2 ;;
		--out)           [ $# -ge 2 ] || die '--out needs a value'; OUT=$2; shift 2 ;;
		--no-build)      NO_BUILD=1; shift ;;
		--sign)          [ $# -ge 2 ] || die '--sign needs a value'; SIGN_IDENTITY=$2; shift 2 ;;
		--no-sign)       SIGN_IDENTITY=''; shift ;;
		--install-agent) INSTALL_AGENT=1; shift ;;
		--app)           [ $# -ge 2 ] || die '--app needs a value'; AGENT_BUNDLE_PATH=$2; shift 2 ;;
		-h|--help)       usage; exit 0 ;;
		*) die "unknown option: $1 (try --help)" ;;
	esac
done

if [ -z "$VERSION" ]; then
	VERSION=$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\(.*\)"[[:space:]]*$/\1/p' \
		"$REPO_ROOT/Cargo.toml" | head -n 1)
	[ -n "$VERSION" ] || VERSION=0.0.0
fi

[ "$UNIVERSAL" -eq 1 ] && ARCHS='aarch64-apple-darwin x86_64-apple-darwin'

# --- build ----------------------------------------------------------------

if [ "$NO_BUILD" -eq 0 ]; then
	(cd "$REPO_ROOT" && cargo --version >/dev/null) || die 'cargo not found in PATH'
	if [ -n "$ARCHS" ]; then
		for arch in $ARCHS; do
			say "Building $arch"
			(cd "$REPO_ROOT" && cargo build --release --target "$arch" \
				-p tided -p tide-cli -p tide-host -p tide-gui) ||
				die "cargo build failed for $arch"
		done
	else
		say 'Building for the host architecture'
		(cd "$REPO_ROOT" && cargo build --release \
			-p tided -p tide-cli -p tide-host -p tide-gui) ||
			die 'cargo build failed'
	fi
fi

# Candidate source directories, most specific last.
SRC_DIRS=''
if [ -n "$ARCHS" ]; then
	for arch in $ARCHS; do
		SRC_DIRS="$SRC_DIRS $REPO_ROOT/target/$arch/release"
	done
fi
SRC_DIRS="$SRC_DIRS ${BINDIR:-$REPO_ROOT/target/release}"

# --- assemble -------------------------------------------------------------

mkdir -p "$OUT"
OUT=$(CDPATH='' cd -- "$OUT" && pwd)
APP="$OUT/$APP_NAME.app"
case "$APP" in
	"$OUT"/*) : ;;
	*) die "refusing to clean unexpected bundle path: $APP" ;;
esac
rm -rf -- "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"

# Merge (or copy) one binary into the bundle.
place_binary() {
	name=$1
	paths=''
	first=''
	count=0
	for dir in $SRC_DIRS; do
		if [ -f "$dir/$name" ]; then
			if [ -z "$paths" ]; then
				paths="$dir/$name"
			else
				paths="$paths $dir/$name"
			fi
			[ -n "$first" ] || first="$dir/$name"
			count=$((count + 1))
		fi
	done
	if [ "$count" -eq 0 ]; then
		return 1
	fi

	dest="$APP/Contents/MacOS/$name"
	if [ "$count" -eq 1 ]; then
		cp "$first" "$dest"
	elif command -v lipo >/dev/null 2>&1; then
		# shellcheck disable=SC2086  # word splitting is the point here
		lipo -create -output "$dest" $paths || return 1
	else
		warn "lipo not found; bundling the first $name instead of a universal binary"
		set -- $paths
		cp "$1" "$dest"
	fi
	chmod 0755 "$dest"
	return 0
}

for bin in $BINARIES; do
	if [ "$bin" = 'tide-gui' ]; then
		place_binary "$bin" || die "tide-gui not found in:$SRC_DIRS
Tide.app is the GUI bundle and needs it: cargo build --release -p tide-gui"
	else
		place_binary "$bin" || warn "binary not found: $bin (skipped)"
	fi
done

install -m 0644 "$SCRIPT_DIR/Info.plist" "$APP/Contents/Info.plist"

# --- icon + version -------------------------------------------------------

make_icns() {
	iconset="$OUT/$APP_NAME.iconset"
	master="$OUT/icon-1024.png"
	rm -rf -- "$iconset"
	if [ -f "$SCRIPT_DIR/$APP_NAME.icns" ]; then
		cp "$SCRIPT_DIR/$APP_NAME.icns" "$APP/Contents/Resources/$APP_NAME.icns"
		return 0
	fi
	if ! command -v iconutil >/dev/null 2>&1; then
		return 1
	fi
	if command -v rsvg-convert >/dev/null 2>&1; then
		rsvg-convert -w 1024 -h 1024 "$SCRIPT_DIR/../linux/tide.svg" -o "$master" || return 1
	elif command -v inkscape >/dev/null 2>&1; then
		inkscape "$SCRIPT_DIR/../linux/tide.svg" --export-type=png \
			--export-filename="$master" -w 1024 -h 1024 >/dev/null 2>&1 || return 1
	else
		return 1
	fi
	mkdir -p "$iconset"
	for size in 16 32 128 256 512; do
		sips -z "$size" "$size" "$master" \
			--out "$iconset/icon_${size}x${size}.png" >/dev/null || return 1
		double=$((size * 2))
		sips -z "$double" "$double" "$master" \
			--out "$iconset/icon_${size}x${size}@2x.png" >/dev/null || return 1
	done
	iconutil -c icns "$iconset" -o "$APP/Contents/Resources/$APP_NAME.icns" || return 1
	rm -rf -- "$iconset" "$master"
}

HAVE_ICNS=0
if [ "$(uname -s)" = 'Darwin' ]; then
	if make_icns; then
		HAVE_ICNS=1
	else
		warn "could not build $APP_NAME.icns (needs rsvg-convert or inkscape plus iconutil)"
	fi
elif [ -f "$SCRIPT_DIR/$APP_NAME.icns" ]; then
	cp "$SCRIPT_DIR/$APP_NAME.icns" "$APP/Contents/Resources/$APP_NAME.icns"
	HAVE_ICNS=1
fi

if [ "$HAVE_ICNS" -eq 1 ]; then
	cat > "$APP/Contents/Resources/ICON.txt" <<EOF
$APP_NAME.icns was generated from packaging/linux/tide.svg.
To replace it, drop a 1024x1024 $APP_NAME.icns next to Info.plist in
packaging/macos/ and rebuild; the build script copies it verbatim.
EOF
else
	cat > "$APP/Contents/Resources/ICON.txt" <<'EOF'
No .icns in this bundle yet, so Finder and the Dock show the generic app icon.

To add one, generate a 1024x1024 ICNS from packaging/linux/tide.svg, e.g.

    rsvg-convert -w 1024 -h 1024 packaging/linux/tide.svg -o icon-1024.png
    mkdir Tide.iconset
    for s in 16 32 128 256 512; do
        sips -z $s $s icon-1024.png --out Tide.iconset/icon-${s}x${s}.png
        sips -z $((s*2)) $((s*2)) icon-1024.png --out Tide.iconset/icon-${s}x${s}@2x.png
    done
    iconutil -c icns Tide.iconset -o packaging/macos/Tide.icns

then rerun packaging/macos/build-app.sh. The script also does this itself when
rsvg-convert/inkscape and iconutil are available.
EOF
fi

if [ "$(uname -s)" = 'Darwin' ] && command -v plutil >/dev/null 2>&1; then
	PLIST="$APP/Contents/Info.plist"
	plutil -replace CFBundleShortVersionString -string "$VERSION" "$PLIST" 2>/dev/null || true
	plutil -replace CFBundleVersion -string "$VERSION" "$PLIST" 2>/dev/null || true
	if [ "$HAVE_ICNS" -eq 1 ]; then
		plutil -replace CFBundleIconFile -string "$APP_NAME" "$PLIST" 2>/dev/null ||
			plutil -insert CFBundleIconFile -string "$APP_NAME" "$PLIST" 2>/dev/null || true
	fi
	plutil -lint "$PLIST" >/dev/null || die "Info.plist is not a valid plist: $PLIST"
fi

# --- sign -----------------------------------------------------------------

if [ -n "$SIGN_IDENTITY" ] && [ "$(uname -s)" = 'Darwin' ]; then
	if command -v codesign >/dev/null 2>&1; then
		say "Signing with identity '$SIGN_IDENTITY'"
		if [ "$SIGN_IDENTITY" = '-' ]; then
			codesign --force --deep -s - "$APP" ||
				warn 'ad-hoc codesign failed; Gatekeeper will complain on other Macs'
		else
			codesign --force --deep --options runtime -s "$SIGN_IDENTITY" "$APP" ||
				die "codesign failed with identity '$SIGN_IDENTITY'"
		fi
	else
		warn 'codesign not found; skipping signature'
	fi
fi

xattr -cr "$APP" 2>/dev/null || true

say ''
say "Built $APP"
say "  bundle id : $BUNDLE_ID"
say "  version   : $VERSION"
say "  size      : $(du -sh "$APP" | cut -f1)"
say '  contents  :'
ls -1 "$APP/Contents/MacOS" | sed 's/^/    MacOS\//'

# --- optional launchd agent ----------------------------------------------

if [ "$INSTALL_AGENT" -eq 1 ]; then
	if [ "$(uname -s)" != 'Darwin' ]; then
		die '--install-agent only works on macOS'
	fi
	agents="$HOME/Library/LaunchAgents"
	logs="$HOME/Library/Logs/Tide"
	mkdir -p "$agents" "$logs"
	dest="$agents/dev.tide.daemon.plist"
	# launchd expands neither ~ nor $HOME: resolve the paths at install time and
	# point ProgramArguments at the bundle we just built unless told otherwise.
	sed -e "s|~/Library|$HOME/Library|g" \
		-e "s|/Applications/Tide.app|$AGENT_BUNDLE_PATH|g" \
		"$SCRIPT_DIR/dev.tide.daemon.plist" > "$dest"
	chmod 0644 "$dest"
	launchctl bootout "gui/$(id -u)" "$dest" >/dev/null 2>&1 || true
	if launchctl bootstrap "gui/$(id -u)" "$dest"; then
		launchctl kickstart -k "gui/$(id -u)/dev.tide.daemon" >/dev/null 2>&1 || true
		say "Installed launchd agent $dest (logs: $logs/tided.log)"
	else
		warn "could not bootstrap the agent; load it by hand with:"
		warn "  launchctl bootstrap gui/$(id -u) $dest"
	fi
fi
