#!/usr/bin/env bash
# Build the release binaries for Tide on the current host.
#
#   packaging/scripts/build-release.sh                 # daemon + CLI + host
#   packaging/scripts/build-release.sh --gui           # ... and the GUI
#   packaging/scripts/build-release.sh --musl          # static x86_64 Linux
#   packaging/scripts/build-release.sh --target aarch64-unknown-linux-gnu
#
# Stripping happens in Cargo: the workspace sets [profile.release]
# strip = "symbols", lto = "fat", codegen-units = 1, panic = "abort". Do not
# strip again by hand; sizes are printed at the end so regressions are visible.
#
# If the repo-local toolchain from packaging/scripts/dev-setup.sh is present it
# is used automatically, so a machine with no system Rust still builds.
set -eu
set -o pipefail

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
REPO_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/../.." && pwd)

TOOLCHAIN_DIR="$REPO_ROOT/.toolchain"
WITH_GUI=0
MUSL=0
TARGET=''
DRY_RUN=0
VERBOSE=0

say() { printf '%s\n' "$*"; }
warn() { printf 'build-release: %s\n' "$*" >&2; }
die() { printf 'build-release: error: %s\n' "$*" >&2; exit 1; }

usage() {
	cat <<'EOF'
Usage: build-release.sh [OPTIONS]

  --gui              Also build tide-gui (the Wayland-native desktop UI)
  --musl             Build for x86_64-unknown-linux-musl (fully static)
  --target TRIPLE    Build for an explicit Rust target triple
  --toolchain DIR    Toolchain root to use (default: <repo>/.toolchain)
  --dry-run          Print the cargo command instead of running it
  -v, --verbose      Pass --verbose to cargo
  -h, --help         This help

Output: <repo>/target/release/ (or <repo>/target/<triple>/release/).
EOF
}

while [ $# -gt 0 ]; do
	case "$1" in
		--gui)       WITH_GUI=1; shift ;;
		--musl)      MUSL=1; shift ;;
		--target)    [ $# -ge 2 ] || die '--target needs a value'; TARGET=$2; shift 2 ;;
		--toolchain) [ $# -ge 2 ] || die '--toolchain needs a value'; TOOLCHAIN_DIR=$2; shift 2 ;;
		--dry-run)   DRY_RUN=1; shift ;;
		-v|--verbose) VERBOSE=1; shift ;;
		-h|--help)   usage; exit 0 ;;
		*) die "unknown option: $1 (try --help)" ;;
	esac
done

if [ "$MUSL" -eq 1 ] && [ -n "$TARGET" ]; then
	die '--musl and --target are mutually exclusive'
fi
if [ "$MUSL" -eq 1 ]; then
	TARGET=x86_64-unknown-linux-musl
fi

# --- toolchain ------------------------------------------------------------

if [ -d "$TOOLCHAIN_DIR/cargo/bin" ]; then
	export RUSTUP_HOME="$TOOLCHAIN_DIR/rustup"
	export CARGO_HOME="$TOOLCHAIN_DIR/cargo"
	PATH="$CARGO_HOME/bin:$PATH"
	export PATH
	say "Using the repo-local toolchain in $TOOLCHAIN_DIR"
else
	say 'Using the cargo on PATH (run packaging/scripts/dev-setup.sh for a pinned one)'
fi

if [ "$DRY_RUN" -eq 0 ]; then
	command -v cargo >/dev/null 2>&1 || die 'cargo not found.
Install Rust (https://rustup.rs) or run packaging/scripts/dev-setup.sh.'
fi

if [ -n "$TARGET" ] && [ "$DRY_RUN" -eq 0 ] && command -v rustup >/dev/null 2>&1; then
	if ! rustup target list --installed | grep -qx "$TARGET"; then
		die "target $TARGET is not installed.
Add it with:  rustup target add $TARGET
(or rerun packaging/scripts/dev-setup.sh)"
	fi
fi

if [ "$MUSL" -eq 1 ] && [ "$DRY_RUN" -eq 0 ]; then
	if ! command -v musl-gcc >/dev/null 2>&1 && ! command -v musl-clang >/dev/null 2>&1; then
		warn 'musl-gcc not found; if the link step fails install musl-tools (Debian/Ubuntu)'
		warn 'or musl (Arch). Recent rustup toolchains usually link fine without it.'
	fi
fi

# --- build ----------------------------------------------------------------

PACKAGES='-p tided -p tide-cli -p tide-host'
if [ "$WITH_GUI" -eq 1 ]; then
	PACKAGES="$PACKAGES -p tide-gui"
fi

LOCK=''
if [ -f "$REPO_ROOT/Cargo.lock" ]; then
	LOCK='--locked'
else
	warn 'Cargo.lock is missing; building without --locked (commit it before releasing)'
fi

CARGO_ARGS="build --release $LOCK $PACKAGES"
if [ -n "$TARGET" ]; then
	CARGO_ARGS="$CARGO_ARGS --target $TARGET"
fi
if [ "$VERBOSE" -eq 1 ]; then
	CARGO_ARGS="$CARGO_ARGS --verbose"
fi

say "cargo $CARGO_ARGS"
if [ "$DRY_RUN" -eq 1 ]; then
	[ -n "$TARGET" ] && say "Output would be: target/$TARGET/release/" || say 'Output would be: target/release/'
	exit 0
fi

# shellcheck disable=SC2086  # the argument list is intentionally word-split
(cd "$REPO_ROOT" && cargo $CARGO_ARGS) || die 'cargo build failed'

# --- report ---------------------------------------------------------------

if [ -n "$TARGET" ]; then
	OUT_DIR="$REPO_ROOT/target/$TARGET/release"
else
	OUT_DIR="$REPO_ROOT/target/release"
fi
[ -d "$OUT_DIR" ] || die "expected output directory is missing: $OUT_DIR"

BINS='tided tide tide-host'
if [ "$WITH_GUI" -eq 1 ]; then
	BINS="$BINS tide-gui"
fi

say ''
say "Release binaries in $OUT_DIR"
printf '  %-10s %8s  %s\n' 'binary' 'size' 'path'
for bin in $BINS; do
	if [ -f "$OUT_DIR/$bin" ]; then
		size=$(du -h "$OUT_DIR/$bin" | cut -f1)
		printf '  %-10s %8s  %s\n' "$bin" "$size" "$OUT_DIR/$bin"
	else
		printf '  %-10s %8s  %s\n' "$bin" 'MISSING' '(did the crate build?)'
	fi
done

total=$(du -ch "$OUT_DIR/tided" "$OUT_DIR/tide" "$OUT_DIR/tide-host" 2>/dev/null |
	tail -n 1 | cut -f1)
if [ -n "$total" ]; then
	say "  total      $total"
fi

if command -v file >/dev/null 2>&1 && [ -f "$OUT_DIR/tided" ]; then
	say ''
	say "  $(file -b "$OUT_DIR/tided")"
fi

if [ "$(uname -s)" = 'Linux' ]; then
	case "$TARGET" in
		''|*linux*)
			say ''
			say 'Next: packaging/linux/install.sh --bindir '"$OUT_DIR"' --extension-id <id>'
			;;
	esac
fi
