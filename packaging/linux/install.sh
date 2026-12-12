#!/bin/sh
# Tide installer for Linux.
#
# Installs the four binaries, the icon, the .desktop entry, the shared-mime-info
# definition and the systemd *user* unit into a prefix the current user owns.
# It never needs root and never writes outside the chosen prefix, ~/.config,
# ~/.local/share (manifest cleanup only) and the binaries themselves.
#
#   ./install.sh                          # ~/.local, enable the user unit
#   ./install.sh --prefix /usr/local      # system-wide (run as root yourself)
#   ./install.sh --extension-id aaaaaaaa  # also write browser native-host files
#   ./install.sh --uninstall              # remove everything this script added
#
# POSIX sh: no bashisms, no GNU-only flags.
set -eu

PROG_NAME='Tide'
SCRIPT_DIR=$(CDPATH= cd "$(dirname "$0")" && pwd)
REPO_ROOT=$(CDPATH= cd "$SCRIPT_DIR/../.." && pwd)

PREFIX="${HOME:-}/.local"
BINDIR=''
EXTENSION_ID=''
BROWSERS='all'
DRY_RUN=0
ACTION='install'
SERVICE_MODE='auto'      # auto | enable | skip
FORCE_AUTOSTART=0
RESTART='auto'           # auto (only if something changed) | always | never
PURGE=0
CHANGED=0

say()  { printf '%s\n' "$*"; }
warn() { printf '%s: %s\n' "$PROG_NAME" "$*" >&2; }
die()  { printf '%s: error: %s\n' "$PROG_NAME" "$*" >&2; exit 1; }

usage() {
	cat <<'EOF'
Usage: install.sh [OPTIONS]

Options:
  --prefix DIR           Installation prefix (default: ~/.local).
                         Binaries go to DIR/bin, data to DIR/share.
  --bindir DIR           Where the built binaries are (default: <repo>/target/release).
  --extension-id ID      Browser extension ID; runs
                         `tide-host install --browser <list> --extension-id ID`.
  --browser LIST         chrome|firefox|edge|brave|all (default: all).
  --autostart            Also install the XDG autostart entry, even when the
                         systemd user manager is available.
  --no-service           Install the unit file but do not enable or start it,
                         and do not install the autostart entry.
  --restart              Restart an already running service unconditionally.
  --no-restart           Never restart an already running service.
  --uninstall            Remove the files this script installed.
  --purge                With --uninstall: also remove config and state in
                         ~/.config/tide and ~/.local/share/tide.
  --dry-run              Print what would happen; change nothing.
  -h, --help             This help.
  -V, --version          Print the version of the binaries found.

The script is idempotent: files are only rewritten when their content changed,
and an unchanged install does not restart the daemon.
EOF
}

while [ $# -gt 0 ]; do
	case "$1" in
	--prefix)       [ $# -ge 2 ] || die 'option --prefix requires a value'; PREFIX=$2; shift 2 ;;
	--prefix=*)     PREFIX=${1#*=}; shift ;;
	--bindir)       [ $# -ge 2 ] || die 'option --bindir requires a value'; BINDIR=$2; shift 2 ;;
	--bindir=*)     BINDIR=${1#*=}; shift ;;
	--extension-id) [ $# -ge 2 ] || die 'option --extension-id requires a value'; EXTENSION_ID=$2; shift 2 ;;
	--extension-id=*) EXTENSION_ID=${1#*=}; shift ;;
	--browser)      [ $# -ge 2 ] || die 'option --browser requires a value'; BROWSERS=$2; shift 2 ;;
	--browser=*)    BROWSERS=${1#*=}; shift ;;
	--autostart)    FORCE_AUTOSTART=1; shift ;;
	--no-service)   SERVICE_MODE='skip'; shift ;;
	--restart)      RESTART='always'; shift ;;
	--no-restart)   RESTART='never'; shift ;;
	--uninstall)    ACTION='uninstall'; shift ;;
	--purge)        PURGE=1; shift ;;
	--dry-run)      DRY_RUN=1; shift ;;
	-h|--help)      usage; exit 0 ;;
	-V|--version)   ACTION='version'; shift ;;
	*)              die "unknown option: $1 (try --help)" ;;
	esac
done

# --- path layout ----------------------------------------------------------

case "$PREFIX" in
	'') die 'prefix must not be empty' ;;
	/)  die 'refusing to install directly into /' ;;
	/*) : ;;
	*)  die "prefix must be an absolute path, got '$PREFIX'" ;;
esac

# Trailing slashes make the messages ugly and can confuse the manifest paths.
while [ "$PREFIX" != '/' ] && [ "${PREFIX%/}" != "$PREFIX" ]; do
	PREFIX=${PREFIX%/}
done

BIN_DIR="$PREFIX/bin"
SHARE_DIR="$PREFIX/share"
APP_DIR="$SHARE_DIR/applications"
ICON_DIR="$SHARE_DIR/icons/hicolor/scalable/apps"
MIME_DIR="$SHARE_DIR/mime/packages"
MIME_DB_DIR="$SHARE_DIR/mime"

XDG_CONFIG="${XDG_CONFIG_HOME:-${HOME:-}/.config}"
XDG_DATA="${XDG_DATA_HOME:-${HOME:-}/.local/share}"
UNIT_DIR="$XDG_CONFIG/systemd/user"
AUTOSTART_DIR="$XDG_CONFIG/autostart"
UNIT_PATH="$UNIT_DIR/tide.service"
AUTOSTART_PATH="$AUTOSTART_DIR/tide-autostart.desktop"

DESKTOP_PATH="$APP_DIR/tide.desktop"
ICON_PATH="$ICON_DIR/tide.svg"
MIME_XML_PATH="$MIME_DIR/tide-mime.xml"

# Native-messaging manifests a browser looks for; only ever touched by name.
# These are the paths `tide-host install` writes and the only files this script
# will clean up outside the prefix.
NM_MANIFEST='com.tide.dm.json'

# --- helpers --------------------------------------------------------------

run() {
	if [ "$DRY_RUN" -eq 1 ]; then
		printf '  would run: %s\n' "$*"
	else
		"$@"
	fi
}

# install_file SRC DEST MODE
# Copies only when the content differs, atomically, so re-running is a no-op
# and a running daemon never sees a half-written binary.
install_file() {
	_src=$1
	_dest=$2
	_mode=$3
	[ -f "$_src" ] || die "missing source file: $_src"
	if [ -f "$_dest" ] && cmp -s "$_src" "$_dest"; then
		if [ "$DRY_RUN" -eq 0 ]; then
			# chmod is idempotent and does not touch mtime; still fixes a file
			# that was unpacked with the wrong mode.
			chmod "$_mode" "$_dest" 2>/dev/null || true
		fi
		return 0
	fi
	if [ "$DRY_RUN" -eq 1 ]; then
		printf '  would install: %s -> %s (%s)\n' "$_src" "$_dest" "$_mode"
		CHANGED=1
		return 0
	fi
	mkdir -p -- "$(dirname "$_dest")"
	_tmp="$_dest.tmp.$$"
	cp -- "$_src" "$_tmp"
	chmod "$_mode" "$_tmp"
	mv -f -- "$_tmp" "$_dest"
	CHANGED=1
}

# remove_file PATH  (only inside the directories this script owns)
remove_file() {
	_target=$1
	case "$_target" in
		"$PREFIX"/*|"$XDG_CONFIG"/*|"$XDG_DATA"/*|"${HOME:-}/.mozilla/"*) : ;;
		*) die "refusing to remove path outside the install tree: $_target" ;;
	esac
	if [ -e "$_target" ] || [ -L "$_target" ]; then
		if [ "$DRY_RUN" -eq 1 ]; then
			printf '  would remove: %s\n' "$_target"
		else
			rm -f -- "$_target"
			printf '  removed %s\n' "$_target"
		fi
		CHANGED=1
	fi
}

# cleanup_manifest DIR - remove only our own manifest from a browser directory.
cleanup_manifest() {
	if [ -f "$1/$NM_MANIFEST" ]; then
		remove_file "$1/$NM_MANIFEST"
	fi
}

# remove_tree DIR - only the two directories that --purge is allowed to drop.
remove_tree() {
	_target=$1
	case "$_target" in
		"$XDG_CONFIG/tide"|"$XDG_DATA/tide") : ;;
		*) die "refusing to purge unexpected path: $_target" ;;
	esac
	if [ -d "$_target" ]; then
		if [ "$DRY_RUN" -eq 1 ]; then
			printf '  would remove directory: %s\n' "$_target"
		else
			rm -rf -- "$_target"
			printf '  removed %s\n' "$_target"
		fi
		CHANGED=1
	fi
}

refresh_caches() {
	if [ "$DRY_RUN" -eq 1 ]; then
		return 0
	fi
	if command -v update-desktop-database >/dev/null 2>&1; then
		update-desktop-database "$APP_DIR" >/dev/null 2>&1 || true
	fi
	if command -v update-mime-database >/dev/null 2>&1 && [ -d "$MIME_DB_DIR" ]; then
		update-mime-database "$MIME_DB_DIR" >/dev/null 2>&1 || true
	fi
	if command -v gtk-update-icon-cache >/dev/null 2>&1 && [ -f "$SHARE_DIR/icons/hicolor/index.theme" ]; then
		gtk-update-icon-cache -q -t "$SHARE_DIR/icons/hicolor" >/dev/null 2>&1 || true
	fi
}

have_user_systemd() {
	command -v systemctl >/dev/null 2>&1 || return 1
	# `show-environment` is the cheapest probe that only succeeds when a user
	# manager is actually reachable (not just the binary being installed).
	systemctl --user show-environment >/dev/null 2>&1
}

# Both rewriters keep a single source of truth in the repo files: the shipped
# unit/desktop file is used verbatim except for the executable path, which has
# to be absolute for systemd and for launchers started outside a login shell.
# awk is used instead of sed so `&`, `|` and `\` in a path need no escaping
# beyond the gsub replacement escape below.
#
# rewrite_exec_value SRC DEST MODE KEY VALUE
#   Replaces the whole value of a `KEY=` line (systemd ExecStart=).
rewrite_exec_value() {
	_src=$1
	_dest=$2
	_mode=$3
	_key=$4
	_value=$5
	if [ "$DRY_RUN" -eq 1 ]; then
		printf '  would install: %s -> %s (%s)\n' "$_src" "$_dest" "$_mode"
		return 0
	fi
	mkdir -p -- "$(dirname "$_dest")"
	_tmp="$_dest.tmp.$$"
	awk -v key="$_key" -v val="$_value" '
		BEGIN { clean = val; gsub(/\\/, "\\\\", clean); gsub(/&/, "\\\\&", clean) }
		index($0, key "=") == 1 { print key "=" clean; next }
		{ print }
	' "$_src" > "$_tmp"
	if [ -f "$_dest" ] && cmp -s "$_tmp" "$_dest"; then
		rm -f -- "$_tmp"
		chmod "$_mode" "$_dest" 2>/dev/null || true
		return 0
	fi
	chmod "$_mode" "$_tmp"
	mv -f -- "$_tmp" "$_dest"
	CHANGED=1
}

# rewrite_token SRC DEST MODE TOKEN REPLACEMENT
#   Rewrites `Exec=`/`TryExec=`/`ExecStart=` lines only, replacing the command
#   token while keeping field codes such as `%u` intact.
rewrite_token() {
	_src=$1
	_dest=$2
	_mode=$3
	_tok=$4
	_value=$5
	if [ "$DRY_RUN" -eq 1 ]; then
		printf '  would install: %s -> %s (%s)\n' "$_src" "$_dest" "$_mode"
		return 0
	fi
	mkdir -p -- "$(dirname "$_dest")"
	_tmp="$_dest.tmp.$$"
	awk -v tok="$_tok" -v val="$_value" '
		BEGIN { clean = val; gsub(/\\/, "\\\\", clean); gsub(/&/, "\\\\&", clean) }
		/^ExecStart=/ || /^Exec=/ || /^TryExec=/ {
			if (index($0, tok) > 0) {
				out = ""
				rest = $0
				while ((i = index(rest, tok)) > 0) {
					out = out substr(rest, 1, i - 1) clean
					rest = substr(rest, i + length(tok))
				}
				print out rest
				next
			}
		}
		{ print }
	' "$_src" > "$_tmp"
	if [ -f "$_dest" ] && cmp -s "$_tmp" "$_dest"; then
		rm -f -- "$_tmp"
		chmod "$_mode" "$_dest" 2>/dev/null || true
		return 0
	fi
	chmod "$_mode" "$_tmp"
	mv -f -- "$_tmp" "$_dest"
	CHANGED=1
}

# --- determine binaries ---------------------------------------------------

if [ -z "$BINDIR" ]; then
	BINDIR="$REPO_ROOT/target/release"
fi

if [ "$ACTION" = 'version' ]; then
	if [ -x "$BINDIR/tided" ]; then
		"$BINDIR/tided" --version || true
	elif [ -x "$BIN_DIR/tided" ]; then
		"$BIN_DIR/tided" --version || true
	else
		die "no tided found in $BINDIR or $BIN_DIR"
	fi
	exit 0
fi

# --- uninstall ------------------------------------------------------------

do_uninstall() {
	say "Uninstalling $PROG_NAME from $PREFIX"

	if [ "$SERVICE_MODE" != 'skip' ] && have_user_systemd; then
		if systemctl --user is-active --quiet tide.service 2>/dev/null; then
			run systemctl --user stop tide.service || true
		fi
		if systemctl --user is-enabled --quiet tide.service 2>/dev/null; then
			run systemctl --user disable tide.service || true
		fi
	fi

	# Ask tide-host to undo its manifests, then fall back to the well-known
	# locations for the ones we know the file name of.
	if [ -x "$BIN_DIR/tide-host" ] && [ "$DRY_RUN" -eq 0 ]; then
		"$BIN_DIR/tide-host" uninstall --browser "$BROWSERS" >/dev/null 2>&1 || true
	fi
	cleanup_manifest "$XDG_CONFIG/google-chrome/NativeMessagingHosts"
	cleanup_manifest "$XDG_CONFIG/google-chrome-beta/NativeMessagingHosts"
	cleanup_manifest "$XDG_CONFIG/chromium/NativeMessagingHosts"
	cleanup_manifest "$XDG_CONFIG/microsoft-edge/NativeMessagingHosts"
	cleanup_manifest "$XDG_CONFIG/BraveSoftware/Brave-Browser/NativeMessagingHosts"
	cleanup_manifest "${HOME:-}/.mozilla/native-messaging-hosts"

	remove_file "$UNIT_PATH"
	remove_file "$AUTOSTART_PATH"
	remove_file "$DESKTOP_PATH"
	remove_file "$MIME_XML_PATH"
	remove_file "$ICON_PATH"
	remove_file "$BIN_DIR/tided"
	remove_file "$BIN_DIR/tide"
	remove_file "$BIN_DIR/tide-host"
	remove_file "$BIN_DIR/tide-gui"

	if [ "$SERVICE_MODE" != 'skip' ] && have_user_systemd; then
		run systemctl --user daemon-reload || true
	fi
	refresh_caches

	if [ "$PURGE" -eq 1 ]; then
		say 'Removing configuration and state (--purge)'
		remove_tree "$XDG_CONFIG/tide"
		remove_tree "$XDG_DATA/tide"
	else
		say 'Kept configuration in '"$XDG_CONFIG/tide"' and state in '"$XDG_DATA/tide"' (use --purge to drop them).'
	fi

	say ''
	say "Done. Downloaded files were never touched."
}

if [ "$ACTION" = 'uninstall' ]; then
	do_uninstall
	exit 0
fi

# --- install --------------------------------------------------------------

[ -d "$BINDIR" ] || die "binary directory not found: $BINDIR
Build first:  packaging/scripts/build-release.sh   (from the repo root)
or point at an existing build:  $0 --bindir /path/to/release"

for _bin in tided tide tide-host; do
	[ -f "$BINDIR/$_bin" ] || die "missing $_bin in $BINDIR (build with: cargo build --release -p tided -p tide-cli -p tide-host)"
done

# Find the closest existing ancestor of the prefix and check that it is
# writable, so "prefix does not exist yet" is not mistaken for a failure.
_probe=$PREFIX
while [ ! -e "$_probe" ] && [ "$_probe" != '/' ] && [ "$_probe" != '.' ]; do
	_probe=$(dirname "$_probe")
done
if [ ! -w "$_probe" ]; then
	die "prefix $PREFIX is not writable by $(id -un) ($_probe is not writable).
For a system-wide install, run as root with --prefix /usr/local, otherwise pick
a prefix you own (the default, ~/.local, always works)."
fi

say "Installing $PROG_NAME into $PREFIX"
say "  binaries from $BINDIR"

for _bin in tided tide tide-host; do
	install_file "$BINDIR/$_bin" "$BIN_DIR/$_bin" 755
done
GUI_INSTALLED=0
if [ -f "$BINDIR/tide-gui" ]; then
	install_file "$BINDIR/tide-gui" "$BIN_DIR/tide-gui" 755
	GUI_INSTALLED=1
else
	warn "tide-gui not found in $BINDIR; installing the headless parts only.
      The .desktop launcher is skipped because it would open nothing; rerun
      after building the GUI (build-release.sh --gui) to add it."
	# Do not leave a launcher behind that silently does nothing.
	if [ -f "$DESKTOP_PATH" ]; then
		remove_file "$DESKTOP_PATH"
	fi
fi

install_file "$SCRIPT_DIR/tide.svg" "$ICON_PATH" 644
install_file "$SCRIPT_DIR/tide-mime.xml" "$MIME_XML_PATH" 644

if [ "$GUI_INSTALLED" -eq 1 ]; then
	# Launchers do not always inherit a login shell's PATH (GNOME's "Run"
	# dialog, the menu cache, `gio launch`), so the entry points at the absolute
	# path of the installed GUI while the field codes stay intact. Rendering
	# straight from the shipped file keeps re-runs byte-identical.
	rewrite_token "$SCRIPT_DIR/tide.desktop" "$DESKTOP_PATH" 644 \
		'tide-gui' "$BIN_DIR/tide-gui"
	if [ "$DRY_RUN" -eq 0 ] && command -v xdg-mime >/dev/null 2>&1; then
		xdg-mime default tide.desktop x-scheme-handler/tide >/dev/null 2>&1 ||
			warn 'could not make tide.desktop the default tide:// handler (xdg-mime failed)'
	fi
fi

# The user unit is always staged so it can be enabled by hand later; enabling
# it is what --no-service turns off.
say "  systemd user unit: $UNIT_PATH"
rewrite_exec_value "$SCRIPT_DIR/tide.service" "$UNIT_PATH" 644 \
	'ExecStart' "$BIN_DIR/tided"

SERVICE_ENABLED=0
if [ "$SERVICE_MODE" = 'skip' ]; then
	say '  --no-service: the unit is installed but not enabled'
elif have_user_systemd; then
	if [ "$DRY_RUN" -eq 1 ]; then
		say "  would run: systemctl --user daemon-reload && enable --now tide.service"
	else
		systemctl --user daemon-reload || warn 'systemctl --user daemon-reload failed'
		if ! systemctl --user is-enabled --quiet tide.service 2>/dev/null; then
			systemctl --user enable tide.service >/dev/null 2>&1 ||
				warn 'could not enable tide.service'
		fi
		_restart=$RESTART
		if [ "$_restart" = 'auto' ]; then
			if [ "$CHANGED" -eq 1 ]; then _restart='always'; else _restart='never'; fi
		fi
		if systemctl --user is-active --quiet tide.service 2>/dev/null; then
			if [ "$_restart" = 'always' ]; then
				if systemctl --user restart tide.service; then
					say '  restarted tide.service (new binaries picked up)'
				else
					warn 'restart failed; check: systemctl --user status tide.service'
				fi
			else
				say '  tide.service is already running with the installed binaries'
			fi
		else
			if systemctl --user start tide.service; then
				say '  started tide.service'
			else
				warn 'start failed; check: systemctl --user status tide.service'
			fi
		fi
		SERVICE_ENABLED=1
	fi
else
	warn 'no reachable systemd user manager; falling back to an XDG autostart entry'
	warn 'tip: run `systemctl --user daemon-reload && systemctl --user enable --now tide.service`'
	warn '     after logging in through systemd (see docs/LINUX.md)'
	FORCE_AUTOSTART=1
fi

if [ "$FORCE_AUTOSTART" -eq 1 ]; then
	say "  autostart entry: $AUTOSTART_PATH"
	# Exec= and TryExec= both become absolute; the rest of the file is shipped
	# verbatim.
	rewrite_token "$SCRIPT_DIR/tide-autostart.desktop" "$AUTOSTART_PATH" 644 \
		'tided' "$BIN_DIR/tided"
	# A systemd-enabled unit and an autostart entry would both start the daemon;
	# the daemon is single-instance and exits 0 in that case, so this is safe,
	# but do not create the duplicate on purpose.
	if [ "$SERVICE_ENABLED" -eq 1 ]; then
		warn 'both the user unit and the autostart entry are installed; the daemon is'
		warn 'single-instance, so keep only one of them if you care about the noise'
	fi
fi

refresh_caches

# --- browser native messaging --------------------------------------------

if [ -n "$EXTENSION_ID" ]; then
	say "  native messaging host for: $BROWSERS (extension $EXTENSION_ID)"
	if [ "$DRY_RUN" -eq 1 ]; then
		say "  would run: $BIN_DIR/tide-host install --browser $BROWSERS --extension-id $EXTENSION_ID"
	else
		"$BIN_DIR/tide-host" install --browser "$BROWSERS" --extension-id "$EXTENSION_ID" ||
			warn 'tide-host install failed; the extension will not be able to reach the daemon'
	fi
else
	say '  native messaging: skipped (no --extension-id given)'
fi

# --- summary --------------------------------------------------------------

say ''
say "Installed:"
say "  daemon   $BIN_DIR/tided"
say "  cli      $BIN_DIR/tide"
say "  host     $BIN_DIR/tide-host"
if [ "$GUI_INSTALLED" -eq 1 ]; then
	say "  gui      $BIN_DIR/tide-gui"
	say "  launcher $DESKTOP_PATH"
fi
say ''
say 'Next steps:'

_i=1
case ":$PATH:" in
	*":$BIN_DIR:"*) : ;;
	*) say "  $_i. Add $BIN_DIR to PATH (e.g. append to ~/.profile):"
	   say "         export PATH=\"$BIN_DIR:\$PATH\""
	   _i=$((_i + 1)) ;;
esac

if [ -z "$EXTENSION_ID" ]; then
	say "  $_i. Wire the browser extension (get the ID from chrome://extensions):"
	say "         tide-host install --browser all --extension-id <id>"
	_i=$((_i + 1))
fi

say "  $_i. Verify:  tide ping && tide ls"
_i=$((_i + 1))

if [ "$SERVICE_ENABLED" -eq 1 ]; then
	say "  $_i. Service: systemctl --user status tide.service"
	say "         Logs:    journalctl --user -u tide.service -f"
else
	say "  $_i. Service: systemctl --user daemon-reload && systemctl --user enable --now tide.service"
fi
say ''
say "Uninstall with: $0 --prefix $PREFIX --uninstall"
