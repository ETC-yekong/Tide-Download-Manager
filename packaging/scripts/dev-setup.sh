#!/usr/bin/env bash
# Install a repo-local Rust toolchain under .toolchain/ so Tide builds the same
# way on every machine, without touching ~/.cargo or ~/.rustup and without
# needing root.
#
#   packaging/scripts/dev-setup.sh            # install / repair
#   packaging/scripts/dev-setup.sh --dry-run  # show what would happen
#
# It is idempotent: an existing toolchain is reused, missing targets are added,
# and re-running never re-downloads rustup unless --force is given.
set -eu
set -o pipefail

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
REPO_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/../.." && pwd)

TOOLCHAIN_DIR=${TOOLCHAIN_DIR:-"$REPO_ROOT/.toolchain"}
RUSTUP_HOME_DIR="$TOOLCHAIN_DIR/rustup"
CARGO_HOME_DIR="$TOOLCHAIN_DIR/cargo"
RUSTUP_INIT="$TOOLCHAIN_DIR/rustup-init"
CHANNEL=${TIDE_TOOLCHAIN:-stable}
FORCE=0
DRY_RUN=0
# Linux musl for static binaries, MSVC for `cargo check -p ... --target
# x86_64-pc-windows-msvc` on Linux (no linker needed for `check`), Apple
# silicon for cross-checking the macOS-only code paths.
TARGETS='x86_64-unknown-linux-musl x86_64-pc-windows-msvc aarch64-apple-darwin'

say() { printf '%s\n' "$*"; }
warn() { printf 'dev-setup: %s\n' "$*" >&2; }
die() { printf 'dev-setup: error: %s\n' "$*" >&2; exit 1; }

usage() {
	cat <<'EOF'
Usage: dev-setup.sh [OPTIONS]

  --channel NAME     Rust channel or version (default: stable)
  --targets "A B"    Target triples to add (default: linux-musl, windows-msvc, apple-darwin)
  --toolchain DIR    Toolchain root (default: <repo>/.toolchain)
  --force            Re-download rustup-init even if a toolchain exists
  --dry-run          Print the planned actions, change nothing
  -h, --help         This help

Nothing outside <repo>/.toolchain is modified, and no system Rust is touched.
EOF
}

while [ $# -gt 0 ]; do
	case "$1" in
		--channel)   [ $# -ge 2 ] || die '--channel needs a value'; CHANNEL=$2; shift 2 ;;
		--targets)   [ $# -ge 2 ] || die '--targets needs a value'; TARGETS=$2; shift 2 ;;
		--toolchain) [ $# -ge 2 ] || die '--toolchain needs a value'; TOOLCHAIN_DIR=$2; shift 2 ;;
		--force)     FORCE=1; shift ;;
		--dry-run)   DRY_RUN=1; shift ;;
		-h|--help)   usage; exit 0 ;;
		*) die "unknown option: $1 (try --help)" ;;
	esac
done

RUSTUP_HOME_DIR="$TOOLCHAIN_DIR/rustup"
CARGO_HOME_DIR="$TOOLCHAIN_DIR/cargo"
RUSTUP_INIT="$TOOLCHAIN_DIR/rustup-init"

export RUSTUP_HOME="$RUSTUP_HOME_DIR"
export CARGO_HOME="$CARGO_HOME_DIR"

# --- host triple ----------------------------------------------------------

case "$(uname -s)" in
	Linux)  OS=unknown-linux-gnu ;;
	Darwin) OS=apple-darwin ;;
	*) die "unsupported host OS: $(uname -s)" ;;
esac
case "$(uname -m)" in
	x86_64|amd64)   CPU=x86_64 ;;
	aarch64|arm64)  CPU=aarch64 ;;
	armv7l)         CPU=armv7 ;;
	*) die "unsupported host architecture: $(uname -m)" ;;
esac
HOST="$CPU-$OS"
case "$OS" in
	unknown-linux-gnu)
		case "$CPU" in
			x86_64|aarch64) : ;;
			*) die "rustup does not ship prebuilt $HOST toolchains" ;;
		esac
		;;
esac

say "Tide dev toolchain"
say "  root      : $TOOLCHAIN_DIR"
say "  host triple: $HOST"
say "  channel   : $CHANNEL"
say "  targets   : $TARGETS"
say ''

mkdir_p() {
	[ -d "$1" ] && return 0
	if [ "$DRY_RUN" -eq 1 ]; then
		say "  would create $1"
	else
		mkdir -p -- "$1"
	fi
}

mkdir_p "$TOOLCHAIN_DIR"
mkdir_p "$RUSTUP_HOME_DIR"
mkdir_p "$CARGO_HOME_DIR"

download() {
	_url=$1
	_dest=$2
	say "  downloading $_url"
	if [ "$DRY_RUN" -eq 1 ]; then
		return 0
	fi
	if command -v curl >/dev/null 2>&1; then
		curl -fL --retry 3 --connect-timeout 20 -o "$_dest" "$_url" ||
			die "download failed: $_url"
	elif command -v wget >/dev/null 2>&1; then
		wget -q -O "$_dest" "$_url" || die "download failed: $_url"
	else
		die 'neither curl nor wget is available to download rustup-init'
	fi
	chmod +x "$_dest"
}

# --- rustup ---------------------------------------------------------------

if [ "$FORCE" -eq 0 ] && [ -x "$CARGO_HOME_DIR/bin/cargo" ] && [ -x "$CARGO_HOME_DIR/bin/rustup" ]; then
	say "Rust toolchain already present in $TOOLCHAIN_DIR, reusing it"
else
	if [ "$DRY_RUN" -eq 1 ]; then
		if [ ! -x "$RUSTUP_INIT" ] || [ "$FORCE" -eq 1 ]; then
			say "  would download https://static.rust-lang.org/rustup/dist/$HOST/rustup-init"
		fi
		say "  would run: $RUSTUP_INIT -y --no-modify-path --profile minimal --default-toolchain $CHANNEL"
	else
		# Fetch the rustup-init binary directly instead of piping a shell
		# script into sh, so the download can be inspected or cached.
		if [ ! -x "$RUSTUP_INIT" ] || [ "$FORCE" -eq 1 ]; then
			if command -v curl >/dev/null 2>&1 || command -v wget >/dev/null 2>&1; then
				download "https://static.rust-lang.org/rustup/dist/$HOST/rustup-init" "$RUSTUP_INIT"
			elif [ -x "$(command -v rustup 2>/dev/null || echo /nonexistent)" ]; then
				die 'no curl/wget; install rustup with the system package manager and rerun'
			else
				die 'no curl or wget found; install one to download rustup-init'
			fi
		fi
		say "Installing $CHANNEL with profile=minimal into $TOOLCHAIN_DIR"
		"$RUSTUP_INIT" -y --no-modify-path --profile minimal \
			--default-toolchain "$CHANNEL" || die 'rustup-init failed'
	fi
fi

# --- targets --------------------------------------------------------------

if [ "$DRY_RUN" -eq 1 ]; then
	for t in $TARGETS; do
		say "  would run: rustup target add $t"
	done
	exit 0
fi

RUSTUP_BIN="$CARGO_HOME_DIR/bin/rustup"
[ -x "$RUSTUP_BIN" ] || die "rustup is missing at $RUSTUP_BIN after installation"

installed=$("$RUSTUP_BIN" target list --installed 2>/dev/null || true)
# The host target is implied by the toolchain itself.
case " $(echo "$installed" | tr '\n' ' ') " in
	*" $HOST "*) : ;;
	*) say "Adding host target $HOST"
	   "$RUSTUP_BIN" target add "$HOST" || warn "could not add $HOST" ;;
esac

for t in $TARGETS; do
	case " $(echo "$installed" | tr '\n' ' ') " in
		*" $t "*)
			say "Target $t already installed"
			;;
		*)
			say "Adding $t"
			"$RUSTUP_BIN" target add "$t" || warn "could not add $t (network?)"
			;;
	esac
done

# Rustfmt and clippy make the local toolchain useful for contributors too.
for component in rustfmt clippy; do
	"$RUSTUP_BIN" component add "$component" >/dev/null 2>&1 || true
done

say ''
say 'Versions:'
"$CARGO_HOME_DIR/bin/cargo" --version | sed 's/^/  /'
"$CARGO_HOME_DIR/bin/rustc" --version | sed 's/^/  /'
say ''
say "Targets: $("$RUSTUP_BIN" target list --installed | tr '\n' ' ')"
say ''
say "Disk usage: $(du -sh "$TOOLCHAIN_DIR" 2>/dev/null | cut -f1)"
say ''
say 'Add this to your shell (or to .envrc) to use the pinned toolchain:'
say ''
say "  export RUSTUP_HOME=\"$TOOLCHAIN_DIR/rustup\""
say "  export CARGO_HOME=\"$TOOLCHAIN_DIR/cargo\""
say "  export PATH=\"$TOOLCHAIN_DIR/cargo/bin:\$PATH\""
say ''
say 'packaging/scripts/build-release.sh picks these up automatically.'
